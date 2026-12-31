//! A Kubernetes bearer for a destructive verb (#274, stormcos#250).
//!
//! The node token is mounted into every engine caller, so it cannot be what
//! decides whether a slab may be formatted or a golden deleted. A destructive
//! call needs the admin token (root-only on the node), or the caller's own
//! Kubernetes bearer, which the engine checks against the node's apiserver:
//!
//! 1. **TokenReview**: is the bearer valid, and who is it (user, groups)?
//! 2. **SubjectAccessReview** for that user: may it `<verb>` the
//!    `storage.storm.io` resource the request names (`volumes`, `slabs`,
//!    `arrays`, `forge`, …)? The release's `storage-admin` ClusterRole grants
//!    these; `storage-viewer` does not (stormcos `47-storage-rbac.yaml`).
//!
//! This is what stormconsole sends for a destructive request (stormconsole#82):
//! the signed-in user's own bearer, after its own SelfSubjectAccessReview.
//! The engine's own credential for the two reviews is `[management.kubernetes]
//! token_file` (allowed to create both, as `system:auth-delegator` is).
//!
//! An answer is cached for a minute per (bearer, resource, verb): a console
//! clicking through a list asks once, and a revoked role takes effect within
//! the minute.
//!
//! **A cluster worker runs no apiserver (#557).** While the node is a worker,
//! `engine-cluster.json` beside the engine's token names the cluster: the
//! endpoint, its CA and the token the cluster issued this engine.
//! stormcluster writes it at a join, by rename, renews it, and removes it at a
//! release. It is looked at on every review, so a join or a release needs no
//! restart, and the answers from before the change are forgotten. Gone, reviews
//! go back to this node's own apiserver. There and not usable, nothing is
//! reviewed (503): falling back would ask an apiserver this node no longer
//! belongs to.
//!
//! **The apiserver's CA may not be there yet (#430).** On a first boot the
//! engine starts while stormcert is still writing `/etc/stormcert/ca.crt`.
//! A CA that cannot be read is "not yet", never "off": a review meanwhile is
//! a 503 that names the file, the file is read again at the next review, and
//! Kubernetes auth comes up as soon as it is there, with no restart. One WARN
//! while it waits, one INFO when it is read.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::config::KubeAuthConfig;

/// How long an answer is kept.
const CACHE_TTL: Duration = Duration::from_secs(60);

/// Who a bearer is, as TokenReview said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KubeUser {
    pub username: String,
    pub groups: Vec<String>,
}

/// The outcome of reviewing a bearer for a verb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Review {
    Allowed(KubeUser),
    /// Valid bearer, not allowed: who, and the apiserver's reason.
    Denied(KubeUser, String),
    /// Not a valid bearer.
    Unauthenticated(String),
    /// The apiserver could not be asked.
    Unavailable(String),
}

/// See the module documentation.
pub struct KubeAuth {
    /// This node's own apiserver, from the config: built once its CA is read
    /// (#430).
    own: Own,
    /// See the module documentation (#557).
    record: Option<PathBuf>,
    followed: Mutex<Option<Followed>>,
    /// Keyed by the bearer's digest, resource, verb, name and namespace: a
    /// review is for one name when the role names resources (#216), and in
    /// one namespace when the volume is in one (#408).
    cache: Mutex<HashMap<(String, String, String, Option<String>, Option<String>), (Instant, Review)>>,
    /// When the engine's auth came up (#749): an own apiserver that refuses
    /// connections this soon after is one still starting.
    born: Instant,
}

/// After a start, this long an own apiserver that refuses connections is
/// said to be not up yet (#749: an SNO's rustkube-apiserver came up 12 s
/// after the engine's first reviews).
pub const OWN_APISERVER_GRACE: std::time::Duration = std::time::Duration::from_secs(600);

/// This node's own apiserver as the config names it, and its client once
/// the CA could be read (#430).
struct Own {
    api_url: String,
    ca: Option<String>,
    token_file: Option<String>,
    state: Mutex<OwnState>,
}

#[derive(Default)]
struct OwnState {
    built: Option<Arc<Target>>,
    /// What was said while waiting, so it is said once and not per review.
    said: Option<String>,
}

impl Own {
    /// The client, built now if the CA has come; an error says what is
    /// missing, and the next call tries again.
    fn target(&self) -> Result<Arc<Target>, String> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = &st.built {
            return Ok(t.clone());
        }
        match self.build() {
            Ok(t) => {
                let t = Arc::new(t);
                if st.said.is_some() {
                    tracing::info!(
                        "kubernetes auth: the apiserver's CA {} is read: bearers are reviewed at {} now",
                        self.ca.as_deref().unwrap_or(""),
                        t.api_url
                    );
                }
                st.built = Some(t.clone());
                st.said = None;
                Ok(t)
            }
            Err(e) => {
                if st.said.as_deref() != Some(e.as_str()) {
                    tracing::warn!("kubernetes auth: {e}; it is read again at the next review, and Kubernetes bearers get a 503 until then");
                    st.said = Some(e.clone());
                }
                Err(e)
            }
        }
    }

    fn build(&self) -> Result<Target, String> {
        let mut b = crate::http::Client::builder().timeout(Duration::from_secs(5));
        if let Some(ca) = &self.ca {
            match std::fs::read(ca) {
                Ok(pem) => b = b.add_root_certificate_pem(pem),
                Err(e) => return Err(format!("the apiserver's CA {ca} is not there yet ({e})")),
            }
        }
        let client = b.build().map_err(|e| match &self.ca {
            Some(ca) => format!("the apiserver's CA {ca} is not usable yet: {e}"),
            None => e.to_string(),
        })?;
        Ok(Target { api_url: self.api_url.clone(), client, bearer: Bearer::File(self.token_file.clone()) })
    }

    /// The client, when it has been built.
    fn built(&self) -> Option<Arc<Target>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).built.clone()
    }
}

/// An apiserver to ask, and the engine's bearer there.
struct Target {
    api_url: String,
    client: crate::http::Client,
    bearer: Bearer,
}

enum Bearer {
    /// Read at each review, so a rotated token is picked up.
    File(Option<String>),
    /// From the record, which a renewal rewrites.
    Value(String),
}

impl Target {
    fn own_token(&self) -> Option<String> {
        match &self.bearer {
            Bearer::File(f) => non_empty(std::fs::read_to_string(f.as_ref()?).ok()),
            Bearer::Value(t) => Some(t.clone()),
        }
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        let r = self
            .client
            .post(format!("{}{path}", self.api_url))
            .bearer(self.own_token().as_deref())
            .json(&body)
            // A TokenReview or a SubjectAccessReview changes nothing: safe to
            // ask again (#359), briefly, since an API call waits on it.
            .send_retried(crate::retry::Policy::QUICK)
            .await
            .map_err(|e| format!("{}{path}: {e}", self.api_url))?;
        let status = r.status();
        let v: Value = r.json().await.map_err(|e| format!("{path}: {e}"))?;
        if !status.is_success() {
            return Err(format!("{path} answered {status}: {}", v["message"].as_str().unwrap_or("")));
        }
        Ok(v)
    }
}

/// The record as last read: which file it was, and what it said.
struct Followed {
    /// Modified, length, inode; `None` when there is no record.
    stamp: Option<(Option<std::time::SystemTime>, u64, u64)>,
    /// The cluster's apiserver; `None`: this node's own.
    target: Result<Option<Arc<Target>>, String>,
}

/// What stormcluster writes (#557).
#[derive(serde::Deserialize)]
struct ClusterRecord {
    api_url: String,
    /// The cluster's CA, PEM.
    #[serde(default)]
    ca: String,
    /// The bearer the cluster issued this engine, allowed `tokenreviews` and
    /// `subjectaccessreviews` there.
    token: String,
}

fn is_loopback_url(url: &str) -> bool {
    let host = url.strip_prefix("http://").unwrap_or("").split(['/', ':']).next().unwrap_or("");
    host == "127.0.0.1" || host == "localhost"
}

fn target_of_record(bytes: &[u8]) -> Result<Target, String> {
    let r: ClusterRecord = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let api_url = r.api_url.trim().trim_end_matches('/').to_string();
    let token = r.token.trim().to_string();
    if token.is_empty() {
        return Err("it has no token".to_string());
    }
    // This token and every caller's bearer go there: not in the clear, and
    // not to a certificate nothing vouches for.
    if api_url.starts_with("https://") {
        if r.ca.trim().is_empty() {
            return Err(format!("{api_url} with no CA"));
        }
    } else if !is_loopback_url(&api_url) {
        return Err(format!("{api_url} is not https"));
    }
    let mut b = crate::http::Client::builder().timeout(Duration::from_secs(5));
    if !r.ca.trim().is_empty() {
        b = b.add_root_certificate_pem(r.ca.into_bytes());
    }
    let client = b.build().map_err(|e| e.to_string())?;
    Ok(Target { api_url, client, bearer: Bearer::Value(token) })
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn digest(token: &str) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(token.as_bytes());
    d.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// The 503's words when this node's own apiserver could not review a
/// bearer and no cluster record sends reviews elsewhere (#557, #749).
pub fn own_unavailable(why: &str, record: &str, since_start: std::time::Duration) -> String {
    let refused = why.contains("Connect") || why.contains("onnection refused");
    if refused && since_start < OWN_APISERVER_GRACE {
        format!(
            "{why} (this node's own apiserver is not answering yet: the engine started {} s ago, and on a node \
             that is its own cluster the apiserver comes up after it; retry. On a worker it is the cluster record \
             at {record} that is missing, which stormcluster writes when the node joins)",
            since_start.as_secs()
        )
    } else {
        format!(
            "{why} (asked this node's own apiserver: there is no cluster record at {record}, which stormcluster writes \
             when the node joins a cluster as a worker)"
        )
    }
}

impl KubeAuth {
    /// From `[management.kubernetes]` and the environment; `None` when no
    /// apiserver is named (Kubernetes bearers are then refused). A CA that
    /// cannot be read yet is no `None` (#430): it is read at the first review.
    pub fn from_config(cfg: Option<&KubeAuthConfig>) -> Option<KubeAuth> {
        let env = |k: &str| non_empty(std::env::var(k).ok());
        let api_url = env("STORMBLOCK_KUBE_API").or_else(|| cfg.map(|c| c.api_url.clone()).and_then(|u| non_empty(Some(u))))?;
        let ca = env("STORMBLOCK_KUBE_CA").or_else(|| cfg.and_then(|c| c.ca_file.clone()));
        let token_file = env("STORMBLOCK_KUBE_TOKEN_FILE").or_else(|| cfg.and_then(|c| c.token_file.clone()));
        let record = env("STORMBLOCK_KUBE_CLUSTER_RECORD")
            .or_else(|| cfg.and_then(|c| c.cluster_record.clone()))
            .map(PathBuf::from)
            .or_else(|| {
                token_file.as_ref().and_then(|f| std::path::Path::new(f).parent()).map(|d| d.join("engine-cluster.json"))
            });
        let own = Own {
            api_url: api_url.trim_end_matches('/').to_string(),
            ca,
            token_file,
            state: Mutex::new(OwnState::default()),
        };
        // Tried now, so a CA that is there is read at start as before, and
        // one that is not is said at start (once, as a WARN).
        let _ = own.target();
        Some(KubeAuth { own, record, followed: Mutex::new(None), cache: Mutex::new(HashMap::new()), born: Instant::now() })
    }

    /// Whom a review asks now, as the record says.
    pub fn api_url(&self) -> String {
        match self.target() {
            Ok(t) => t.api_url.clone(),
            Err(_) => match &self.record {
                Some(p) if p.exists() => p.display().to_string(),
                _ => self.own.api_url.clone(),
            },
        }
    }

    /// [`target`](Self::target) from an async caller (#764): it stats and
    /// reads files that, on a node, live on volumes this engine serves. Run
    /// in place on a runtime worker, a stat that waits on one of those
    /// volumes held the worker, and the tasks queued on it, while the
    /// volume's I/O waited on them: pvetest3 14.12's workers sat in D in
    /// `vfs_statx` → `ext4_lookup` while fastetcd-data's writes went
    /// unanswered. Told to the runtime as blocking, its other tasks move to
    /// another worker meanwhile.
    fn target_blocking(&self) -> Result<Arc<Target>, String> {
        off_worker(|| self.target())
    }

    /// The apiserver to ask: the cluster's while the record is there, else
    /// this node's. An error means nothing can be reviewed.
    fn target(&self) -> Result<Arc<Target>, String> {
        match self.followed_target()? {
            Some(t) => Ok(t),
            None => self.own.target(),
        }
    }

    /// The cluster's apiserver while the record is there; `None`: this
    /// node's own.
    fn followed_target(&self) -> Result<Option<Arc<Target>>, String> {
        let Some(path) = &self.record else { return Ok(None) };
        use std::os::unix::fs::MetadataExt;
        let stamp = match std::fs::metadata(path) {
            Ok(m) => Some((m.modified().ok(), m.len(), m.ino())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let mut followed = self.followed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = followed.as_ref() {
            if f.stamp == stamp {
                return f.target.clone();
            }
        }
        let first = followed.is_none();
        let target = match stamp {
            None => Ok(None),
            Some(_) => std::fs::read(path)
                .map_err(|e| e.to_string())
                .and_then(|b| target_of_record(&b))
                .map(|t| Some(Arc::new(t)))
                .map_err(|e| format!("{}: {e}", path.display())),
        };
        match &target {
            Err(e) => tracing::error!("kubernetes auth: no bearer can be reviewed: the cluster's record {e}"),
            Ok(Some(t)) => tracing::info!("kubernetes auth: bearers are reviewed at {} now", t.api_url),
            Ok(None) if !first => tracing::info!("kubernetes auth: bearers are reviewed at {} now", self.own.api_url),
            Ok(None) => {}
        }
        *followed = Some(Followed { stamp, target: target.clone() });
        drop(followed);
        // What another apiserver said is not what this one says.
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
        target
    }

    /// Why this node's own apiserver was asked, when it could not answer: no
    /// cluster record was there (#557). On a worker that is the cause (12.69:
    /// the cluster could not issue its tokens, so stormcluster wrote none),
    /// and the 503 says so rather than only naming 127.0.0.1:6443.
    ///
    /// Soon after a start, a refused connection is the node's own apiserver
    /// still coming up (#749: every SNO reboot answered the registry's
    /// deletes with the worker hint): said first, with a retry.
    fn why_own(&self, target: &Arc<Target>, why: String) -> String {
        match &self.record {
            Some(path) if self.own.built().is_some_and(|o| Arc::ptr_eq(target, &o)) => {
                own_unavailable(&why, &path.display().to_string(), self.born.elapsed())
            }
            _ => why,
        }
    }

    /// The cluster's Nodes (#520, `[fabric] peers_from = "kubernetes"`): each
    /// Node's name and its `InternalIP`s, as the apiserver lists them. The
    /// engine's own bearer must be allowed `list nodes`.
    pub async fn list_nodes(&self) -> Result<Vec<(String, Vec<String>)>, String> {
        let items = self.list("/api/v1/nodes").await.map_err(|(_, e)| e)?;
        Ok(nodes_of(&serde_json::json!({ "items": items })))
    }

    /// Every object of the collection at `path`, page by page (#886): the
    /// whole list or an error, never part of one. An apiserver may answer a
    /// list in pages whether or not a limit was asked (rustkube: 500), and
    /// what is not in a list is created, or taken for deleted, by those who
    /// read it. A list whose token has expired (410) is begun again. The
    /// error is the HTTP status (0: no answer) and what was said.
    pub async fn list(&self, path: &str) -> Result<Vec<Value>, (u16, String)> {
        let mut begun = 0;
        'whole: loop {
            begun += 1;
            let mut items: Vec<Value> = Vec::new();
            let mut token = String::new();
            loop {
                let mut url = format!("{path}?limit={LIST_PAGE}");
                if !token.is_empty() {
                    // rustkube's is the storage key as it is, `/` and all.
                    url.push_str(&format!("&continue={}", crate::mgmt::peers::urlencode(&token)));
                }
                let (code, v) = self.call("GET", &url, None).await.map_err(|e| (0, e))?;
                if code == 410 && !token.is_empty() && begun < LIST_TRIES {
                    tracing::debug!("kubernetes: the list of {path} expired after {} objects: begun again (#886)", items.len());
                    continue 'whole;
                }
                if !(200..300).contains(&code) {
                    let said = v["message"].as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
                    return Err((code, format!("GET {path} answered {code}: {said} ({} objects read)", items.len())));
                }
                match v.get("items") {
                    Some(Value::Array(page)) => items.extend(page.iter().cloned()),
                    // What a Go server writes for an empty list.
                    Some(Value::Null) => {}
                    _ => return Err((code, format!("GET {path} answered {code} and no list"))),
                }
                let next = v["metadata"]["continue"].as_str().unwrap_or_default();
                if next.is_empty() {
                    return Ok(items);
                }
                if next == token {
                    return Err((code, format!("GET {path}: the same page again after {} objects", items.len())));
                }
                token = next.to_string();
            }
        }
    }

    /// One call to the apiserver with the engine's own bearer (#655: the
    /// engine's objects published as CRDs): `method` is GET, POST, PUT,
    /// PATCH (a JSON merge patch) or DELETE; `path` starts at `/apis`. The
    /// HTTP status and the body; an error when nothing answered.
    pub async fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value), String> {
        let t = self.target_blocking()?;
        let url = format!("{}{path}", t.api_url);
        let c = &t.client;
        let rb = match method {
            "GET" => c.get(&url),
            "POST" => c.post(&url),
            "PUT" => c.put(&url),
            "PATCH" => c.patch(&url),
            "DELETE" => c.delete(&url),
            m => return Err(format!("{m} {url}: not a method the engine sends")),
        };
        let rb = match (method, body) {
            ("PATCH", Some(b)) => rb.merge_patch(b),
            (_, Some(b)) => rb.json(b),
            (_, None) => rb,
        };
        // A listing of every volume can be large (forge: thousands).
        let r = rb
            .bearer(t.own_token().as_deref())
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| format!("{method} {url}: {e}"))?;
        let status = r.status().as_u16();
        let text = r.text().await.map_err(|e| format!("{method} {url}: {e}"))?;
        let v = serde_json::from_str(&text).unwrap_or(Value::String(text));
        Ok((status, v))
    }

    /// May `bearer` `verb` the `storage.storm.io` resource `resource` (named
    /// `name`, when there is one)?
    pub async fn review(&self, bearer: &str, resource: &str, verb: &str, name: Option<&str>) -> Review {
        self.review_in(bearer, resource, verb, name, None).await
    }

    /// [`review`](Self::review) in a namespace (#408): a volume's, so a Role
    /// in a family's namespace on forge's apiserver grants it that family's
    /// volumes and no other's. `None`: the cluster-wide question.
    pub async fn review_in(&self, bearer: &str, resource: &str, verb: &str, name: Option<&str>, namespace: Option<&str>) -> Review {
        self.cached(Who::Bearer(bearer), resource, verb, name, namespace).await
    }

    /// [`review_in`](Self::review_in) for a user already known (#731): a
    /// client certificate the node CA verified, which is who the apiserver
    /// would take it for. No TokenReview: only the SubjectAccessReview.
    pub async fn review_identity(
        &self,
        user: &KubeUser,
        resource: &str,
        verb: &str,
        name: Option<&str>,
        namespace: Option<&str>,
    ) -> Review {
        self.cached(Who::User(user), resource, verb, name, namespace).await
    }

    async fn cached(&self, who: Who<'_>, resource: &str, verb: &str, name: Option<&str>, namespace: Option<&str>) -> Review {
        let target = match self.target_blocking() {
            Ok(t) => t,
            Err(e) => return Review::Unavailable(e),
        };
        // A bearer by its digest; a user by its name and groups, apart from
        // every digest (a `user:` key is never a hex digest).
        let id = match &who {
            Who::Bearer(b) => digest(b),
            Who::User(u) => format!("user:{}\0{}", u.username, u.groups.join("\0")),
        };
        let key = (id, resource.to_string(), verb.to_string(), name.map(str::to_string), namespace.map(str::to_string));
        if let Some((at, r)) = self.cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            if at.elapsed() < CACHE_TTL && !matches!(r, Review::Unavailable(_)) {
                return r.clone();
            }
        }
        let r = match who {
            Who::Bearer(b) => review_uncached(&target, b, resource, verb, name, namespace).await,
            Who::User(u) => access_review(&target, u.clone(), None, resource, verb, name, namespace).await,
        };
        let r = match r {
            Review::Unavailable(why) => Review::Unavailable(self.why_own(&target, why)),
            r => r,
        };
        if !matches!(r, Review::Unavailable(_)) {
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            c.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
            c.insert(key, (Instant::now(), r.clone()));
        }
        r
    }
}

/// Whom a review is for.
enum Who<'a> {
    Bearer(&'a str),
    User(&'a KubeUser),
}

async fn review_uncached(t: &Target, bearer: &str, resource: &str, verb: &str, name: Option<&str>, namespace: Option<&str>) -> Review {
    let tr = match t
        .post(
            "/apis/authentication.k8s.io/v1/tokenreviews",
            json!({ "apiVersion": "authentication.k8s.io/v1", "kind": "TokenReview", "spec": { "token": bearer } }),
        )
        .await
    {
        Ok(v) => v,
        Err(e) => return Review::Unavailable(e),
    };
    if tr["status"]["authenticated"] != json!(true) {
        return Review::Unauthenticated(tr["status"]["error"].as_str().unwrap_or("not authenticated").to_string());
    }
    let user = KubeUser {
        username: tr["status"]["user"]["username"].as_str().unwrap_or("").to_string(),
        groups: tr["status"]["user"]["groups"]
            .as_array()
            .map(|g| g.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default(),
    };
    access_review(t, user, Some(tr["status"]["user"]["uid"].clone()), resource, verb, name, namespace).await
}

/// The SubjectAccessReview: may `user` `verb` the `storage.storm.io`
/// resource?
async fn access_review(
    t: &Target,
    user: KubeUser,
    uid: Option<Value>,
    resource: &str,
    verb: &str,
    name: Option<&str>,
    namespace: Option<&str>,
) -> Review {
    let mut attrs = json!({ "group": "storage.storm.io", "resource": resource, "verb": verb });
    if let Some(n) = name {
        attrs["name"] = json!(n);
    }
    if let Some(ns) = namespace {
        attrs["namespace"] = json!(ns);
    }
    let mut spec = json!({
        "user": user.username,
        "groups": user.groups,
        "resourceAttributes": attrs,
    });
    if let Some(uid) = uid.filter(|u| !u.is_null()) {
        spec["uid"] = uid;
    }
    let sar = match t
        .post(
            "/apis/authorization.k8s.io/v1/subjectaccessreviews",
            json!({
                "apiVersion": "authorization.k8s.io/v1",
                "kind": "SubjectAccessReview",
                "spec": spec,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(e) => return Review::Unavailable(e),
    };
    if sar["status"]["allowed"] == json!(true) {
        Review::Allowed(user)
    } else {
        let why = sar["status"]["reason"].as_str().unwrap_or("not allowed").to_string();
        Review::Denied(user, why)
    }
}

/// Objects asked for in one page of a list (#886).
const LIST_PAGE: usize = 500;
/// Times one list is begun before an expired token is an error.
const LIST_TRIES: usize = 3;

/// Each Node of a `NodeList`: its name and `InternalIP` addresses.
pub fn nodes_of(list: &Value) -> Vec<(String, Vec<String>)> {
    list["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|n| {
                    let name = n["metadata"]["name"].as_str()?.to_string();
                    let ips = n["status"]["addresses"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter(|x| x["type"] == "InternalIP")
                                .filter_map(|x| x["address"].as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    Some((name, ips))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One destructive call, as the audit log keeps it (#274).
#[derive(Debug, Clone, serde::Serialize)]
pub struct AuditRecord {
    /// Unix seconds.
    pub at: u64,
    /// `admin-token`, `node-token` (audit mode), `kubernetes:<user>`, or
    /// `none` / `unknown-bearer` for a refusal.
    pub who: String,
    pub method: String,
    pub path: String,
    /// The `storage.storm.io` resource and verb, and the name when the path
    /// has one: which slab, volume, array.
    pub resource: String,
    pub verb: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// `allowed`, `allowed-audit-only` (would be refused under enforce), or
    /// `refused`.
    pub decision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The response's status, for an allowed call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

/// Append one record to the audit log, and say it in the log as well.
pub fn audit(path: Option<&std::path::Path>, rec: &AuditRecord) {
    tracing::info!(
        target: "stormblock::audit",
        who = %rec.who, method = %rec.method, path = %rec.path, decision = %rec.decision,
        status = rec.status.unwrap_or(0), "destructive call"
    );
    if let Some(p) = path {
        append_audit(p, rec);
    }
}

/// One record's line in the audit log, and nothing else.
pub fn append_audit(p: &std::path::Path, rec: &AuditRecord) {
    let line = match serde_json::to_string(rec) {
        Ok(l) => l,
        Err(_) => return,
    };
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o640);
    }
    match opts.open(p) {
        Ok(mut f) => {
            let _ = writeln!(f, "{line}");
        }
        Err(e) => tracing::warn!("audit log {}: {e}", p.display()),
    }
}

/// Run `f`, which may block on a file a served volume holds, without holding
/// a runtime worker's queue (#764): `block_in_place` on a multi-thread
/// runtime hands the worker's other tasks to another thread first. On a
/// current-thread runtime (a test's), or outside one, it runs as it is.
pub fn off_worker<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

#[cfg(test)]
mod off_worker_tests {
    /// #764: a read that waits on what another task of the same runtime must
    /// do (a stat of a file on a volume this engine serves, waiting on that
    /// volume's I/O) completes from `off_worker` even with one worker: the
    /// worker's other tasks run elsewhere meanwhile. In place it waited
    /// forever, as pvetest3's workers did in `vfs_statx`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_blocking_read_does_not_hold_the_tasks_it_waits_on() {
        let (tx, rx) = std::sync::mpsc::channel::<u8>();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        // The "I/O" the read waits on: a task on this same runtime.
        tokio::spawn(async move {
            let _ = go_rx.await;
            tx.send(7).unwrap();
        });
        let got = super::off_worker(|| {
            go_tx.send(()).unwrap();
            rx.recv_timeout(std::time::Duration::from_secs(10))
        });
        assert_eq!(got, Ok(7), "the task it waited on ran while it blocked");
    }
}

#[cfg(test)]
mod own_apiserver_tests {
    use super::*;

    /// #749: an own apiserver that refuses connections soon after a start is
    /// one still coming up; later, or another fault, the worker hint (#557).
    #[test]
    fn an_own_apiserver_still_starting_is_said_so() {
        use std::time::Duration;
        let rec = "/etc/stormcert/engine-cluster.json";
        let refused = "https://127.0.0.1:6443/apis/authentication.k8s.io/v1/tokenreviews: request failed: client error (Connect)";
        let s = own_unavailable(refused, rec, Duration::from_secs(19));
        assert!(s.contains("not answering yet") && s.contains("19 s ago") && s.contains("retry") && s.contains(rec), "{s}");
        let s = own_unavailable(refused, rec, OWN_APISERVER_GRACE);
        assert!(!s.contains("not answering yet") && s.contains("no cluster record at") && s.contains("as a worker"), "{s}");
        let s = own_unavailable("answered 500", rec, Duration::from_secs(5));
        assert!(!s.contains("not answering yet") && s.contains("no cluster record at"), "{s}");
    }
}
