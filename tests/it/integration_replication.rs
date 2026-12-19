//! `Replication` (#656) between two engines: the peer serves its listing and
//! legs over HTTP and the bytes over NVMe/TCP (the transport of
//! `integration_pull`); the replica copies a golden whole and a clone of it
//! as a clone of its own copy, only what the clone holds, and the bytes come
//! out the same.

use crate::integration_pull::{all_of, by_name, engine, put, serve, served_here};
use stormblock::volume::DEFAULT_EXTENT_SIZE;

use tempfile::TempDir;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_golden_and_its_clone_replicated() {
    let (da, db) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (peer, here) = (engine(&da, true).await, engine(&db, false).await);
    let x = DEFAULT_EXTENT_SIZE;
    // The peer: a golden with data in extents 0 and 2, and a clone of it
    // that rewrote extent 2 and wrote extent 3, both sealed.
    let golden = {
        let mut vm = peer.volume_manager.lock().await;
        vm.create_volume_any("golden-base-aaaa", 4 * x).await.unwrap()
    };
    put(&peer, golden, 0, 0x11, 4096).await;
    put(&peer, golden, 2 * x + 8192, 0x22, 4096).await;
    peer.volume_manager.lock().await.seal_volume(golden, None).await.unwrap();
    let clone = peer.volume_manager.lock().await.create_snapshot(golden, "golden-app-bbbb").await.unwrap();
    put(&peer, clone, 2 * x, 0x33, 4096).await;
    put(&peer, clone, 3 * x, 0x44, 4096).await;
    peer.volume_manager.lock().await.seal_volume(clone, None).await.unwrap();
    // Something the default selection leaves alone: writable.
    let _scratch = peer.volume_manager.lock().await.create_volume_any("scratch", x).await.unwrap();

    let (purl, ph) = serve(peer.clone()).await;
    let (hurl, hh) = serve(here.clone()).await;
    let c = reqwest::Client::new();
    let made = c
        .post(format!("{hurl}/apis/storage.storm.io/v1/replications"))
        .json(&serde_json::json!({ "metadata": { "name": "forge" }, "spec": { "from": { "engine": purl }, "what": ["goldens"] } }))
        .send()
        .await
        .unwrap();
    assert_eq!(made.status(), 201, "{}", made.text().await.unwrap());

    let mut last = String::new();
    for _ in 0..200 {
        last = c.get(format!("{hurl}/apis/storage.storm.io/v1/replications/forge")).send().await.unwrap().text().await.unwrap();
        if last.contains(r#""phase":"Synced""#) || last.contains(r#""phase":"Failed""#) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(last.contains(r#""phase":"Synced","items":{"total":2,"done":2,"failed":0}"#), "{last}");

    let g = by_name(&here, "golden-base-aaaa").await.expect("the golden is here");
    let k = by_name(&here, "golden-app-bbbb").await.expect("the clone is here");
    assert!(by_name(&here, "scratch").await.is_none(), "a writable volume is not taken by default");
    {
        let vm = here.volume_manager.lock().await;
        assert!(vm.is_sealed(&g) && vm.is_sealed(&k));
        assert_eq!(vm.parent(&k), Some(g), "the clone is a clone of the golden's copy here");
    }
    assert!(all_of(&here, g).await == all_of(&peer, golden).await, "the golden's bytes");
    assert!(all_of(&here, k).await == all_of(&peer, clone).await, "the clone's bytes");
    assert_eq!(served_here(&peer).await, 0, "every namespace the copies read let go of");

    // Again: nothing is copied twice, and it is still Synced.
    let again = c
        .put(format!("{hurl}/apis/storage.storm.io/v1/replications/forge"))
        .json(&serde_json::json!({ "spec": { "from": { "engine": purl }, "what": ["goldens"], "select": { "names": ["golden-*"] } } }))
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 200);
    for _ in 0..200 {
        last = c.get(format!("{hurl}/apis/storage.storm.io/v1/replications/forge")).send().await.unwrap().text().await.unwrap();
        if last.contains(r#""observedGeneration":2"#) && last.contains(r#""phase":"Synced""#) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(last.contains(r#""bytes":{"total":"#) && last.contains(r#""phase":"Synced","items":{"total":2,"done":2"#), "{last}");
    let count = here.volume_manager.lock().await.volume_ids().len();
    assert_eq!(count, 2, "nothing made twice");
    let list: serde_json::Value = c.get(format!("{hurl}/apis/storage.storm.io/v1/replications")).send().await.unwrap().json().await.unwrap();
    assert_eq!(list["kind"], "ReplicationList");
    assert_eq!(list["items"][0]["metadata"]["name"], "forge");
    let bad = c
        .post(format!("{hurl}/apis/storage.storm.io/v1/replications"))
        .json(&serde_json::json!({ "metadata": { "name": "bad" }, "spec": { "from": {}, "mode": "once" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 422, "no peer engine");
    let gone = c.delete(format!("{hurl}/apis/storage.storm.io/v1/replications/forge")).send().await.unwrap();
    assert_eq!(gone.status(), 200);
    assert!(by_name(&here, "golden-app-bbbb").await.is_some(), "deleting the Replication deletes nothing it copied");
    ph.abort();
    hh.abort();
}

/// A writable peer volume (#660) with `spec.writable: snapshot`: copied as
/// of a snapshot taken on the peer, the bytes the same, never sealed here,
/// and the snapshot deleted on the peer once read. Without the word it is
/// an error, never half copied.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_writable_volume_replicated_through_a_snapshot_on_the_peer() {
    let (da, db) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (peer, here) = (engine(&da, true).await, engine(&db, false).await);
    let x = DEFAULT_EXTENT_SIZE;
    let scratch = peer.volume_manager.lock().await.create_volume_any("scratch", 2 * x).await.unwrap();
    put(&peer, scratch, 0, 0x55, 4096).await;
    put(&peer, scratch, x + 4096, 0x66, 8192).await;

    let (purl, ph) = serve(peer.clone()).await;
    let (hurl, hh) = serve(here.clone()).await;
    let c = reqwest::Client::new();
    let wait = |name: &'static str| {
        let (c, hurl) = (c.clone(), hurl.clone());
        async move {
            let mut last = String::new();
            for _ in 0..200 {
                last = c.get(format!("{hurl}/apis/storage.storm.io/v1/replications/{name}")).send().await.unwrap().text().await.unwrap();
                if last.contains(r#""phase":"Synced""#) || last.contains(r#""phase":"Failed""#) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            last
        }
    };

    // Without `writable`: listed as an error, nothing made.
    let made = c
        .post(format!("{hurl}/apis/storage.storm.io/v1/replications"))
        .json(&serde_json::json!({ "metadata": { "name": "plain" }, "spec": { "from": { "engine": purl }, "what": ["volumes"] } }))
        .send()
        .await
        .unwrap();
    assert_eq!(made.status(), 201, "{}", made.text().await.unwrap());
    let last = wait("plain").await;
    assert!(last.contains(r#""phase":"Failed""#) && last.contains("spec.writable: snapshot"), "{last}");
    assert!(by_name(&here, "scratch").await.is_none(), "not half copied");
    c.delete(format!("{hurl}/apis/storage.storm.io/v1/replications/plain")).send().await.unwrap();

    let bad = c
        .post(format!("{hurl}/apis/storage.storm.io/v1/replications"))
        .json(&serde_json::json!({ "metadata": { "name": "bad" }, "spec": { "from": { "engine": purl }, "what": ["volumes"], "writable": "live" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 422, "writable is snapshot or unset");

    let made = c
        .post(format!("{hurl}/apis/storage.storm.io/v1/replications"))
        .json(&serde_json::json!({ "metadata": { "name": "snap" }, "spec": { "from": { "engine": purl }, "what": ["volumes"], "writable": "snapshot" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(made.status(), 201, "{}", made.text().await.unwrap());
    let last = wait("snap").await;
    assert!(last.contains(r#""phase":"Synced","items":{"total":1,"done":1,"failed":0}"#), "{last}");
    let s = by_name(&here, "scratch").await.expect("the writable volume is here");
    assert!(!here.volume_manager.lock().await.is_sealed(&s), "a copy of a writable volume takes writes here too");
    assert!(all_of(&here, s).await == all_of(&peer, scratch).await, "the bytes as of the snapshot");
    assert_eq!(peer.volume_manager.lock().await.volume_ids().len(), 1, "the snapshot on the peer was deleted");
    assert_eq!(served_here(&peer).await, 0, "the snapshot's namespace let go of");
    ph.abort();
    hh.abort();
}

/// `what: [images]` (#660 item 2): the node's registry is asked to sync the
/// peer registry (`POST /v1/sync`, stormblock-registry#178) and the sync is
/// followed to its end, its totals in `status.images`; a sync that fails
/// is the pass's failed item. The registry is a stand-in here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn images_are_synced_through_the_node_registry() {
    use axum::routing::{get, post};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Fake {
        asked: Mutex<Vec<serde_json::Value>>,
        reads: AtomicU32,
        fail: std::sync::atomic::AtomicBool,
    }
    let fake = Arc::new(Fake::default());
    let f1 = fake.clone();
    let f2 = fake.clone();
    let router = axum::Router::new()
        .route(
            "/v1/sync",
            post(move |axum::Json(b): axum::Json<serde_json::Value>| {
                let f = f1.clone();
                async move {
                    f.asked.lock().unwrap().push(b);
                    f.reads.store(0, Ordering::SeqCst);
                    (axum::http::StatusCode::ACCEPTED, axum::Json(serde_json::json!({"sync": {"id": "sync-7", "status": "scanning"}, "url": "/v1/replications/sync-7"})))
                }
            }),
        )
        .route(
            "/v1/replications/{id}",
            get(move |axum::extract::Path(id): axum::extract::Path<String>| {
                let f = f2.clone();
                async move {
                    let n = f.reads.fetch_add(1, Ordering::SeqCst);
                    let failing = f.fail.load(Ordering::SeqCst);
                    let status = match n { 0 => "scanning", 1 => "running", _ if failing => "failed", _ => "done" };
                    let errors: Vec<&str> = if failing && n >= 2 { vec!["apps/x@sha256:ab: the peer answered 404"] } else { vec![] };
                    axum::Json(serde_json::json!({"id": id, "peer": "forge-g16-lo-5443", "status": status, "errors": errors,
                        "totals": {"references": 3, "done": if n >= 2 { 3 - u64::from(failing) } else { 1 }, "failed": u64::from(failing && n >= 2), "pending": 0, "bytes": 300, "bytes_done": 300}}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let raddr = listener.local_addr().unwrap();
    let rh = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    // The node registry is this stand-in; nextest runs each test in its own process.
    std::env::set_var("STORMBLOCK_REGISTRY_URL", format!("http://{raddr}"));

    let db = TempDir::new().unwrap();
    let here = engine(&db, false).await;
    let (hurl, hh) = serve(here.clone()).await;
    let c = reqwest::Client::new();
    let wait = |name: &'static str| {
        let (c, hurl) = (c.clone(), hurl.clone());
        async move {
            let mut last = String::new();
            for _ in 0..200 {
                last = c.get(format!("{hurl}/apis/storage.storm.io/v1/replications/{name}")).send().await.unwrap().text().await.unwrap();
                if last.contains(r#""phase":"Synced""#) || last.contains(r#""phase":"Failed""#) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            last
        }
    };
    let made = c
        .post(format!("{hurl}/apis/storage.storm.io/v1/replications"))
        .json(&serde_json::json!({ "metadata": { "name": "imgs" }, "spec": { "from": { "registry": "https://forge.g16.lo:5443" }, "what": ["images"], "select": { "repos": ["stormcos/*"] } } }))
        .send()
        .await
        .unwrap();
    assert_eq!(made.status(), 201, "{}", made.text().await.unwrap());
    let last = wait("imgs").await;
    assert!(last.contains(r#""phase":"Synced","items":{"total":1,"done":1,"failed":0}"#), "{last}");
    let v: serde_json::Value = serde_json::from_str(&last).unwrap();
    assert_eq!(v["status"]["images"]["sync"], "sync-7", "{v}");
    assert_eq!(v["status"]["images"]["status"], "done");
    assert_eq!((v["status"]["images"]["references"].as_u64(), v["status"]["images"]["done"].as_u64()), (Some(3), Some(3)));
    assert_eq!(fake.asked.lock().unwrap()[0], serde_json::json!({"peer": {"url": "https://forge.g16.lo:5443"}, "repos": ["stormcos/*"], "mode": "once"}));

    // A sync that fails: the pass's one failed item, named `images`.
    fake.fail.store(true, Ordering::SeqCst);
    let again = c
        .put(format!("{hurl}/apis/storage.storm.io/v1/replications/imgs"))
        .json(&serde_json::json!({ "spec": { "from": { "registry": "forge" }, "what": ["images"] } }))
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 200);
    let mut last = String::new();
    for _ in 0..200 {
        last = wait("imgs").await;
        if last.contains(r#""observedGeneration":2"#) && last.contains(r#""phase":"Failed""#) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(last.contains(r#""phase":"Failed","items":{"total":1,"done":0,"failed":1}"#), "{last}");
    assert!(last.contains(r#""reference":"images""#) && last.contains("apps/x@sha256:ab"), "{last}");
    assert_eq!(fake.asked.lock().unwrap().len(), 2, "a new generation is a new sync");
    assert_eq!(fake.asked.lock().unwrap()[1]["peer"], "forge", "a peer the registry knows, by name");
    rh.abort();
    hh.abort();
}

/// #813: a volume pulled here by name before the mirror reached it is held
/// (done, never failed), the same pass after pass; a volume of that name
/// that is not the peer's (here not sealed) is an error that says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_pulled_by_name_is_held_by_the_mirror() {
    let (da, db) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (peer, here) = (engine(&da, true).await, engine(&db, false).await);
    let x = DEFAULT_EXTENT_SIZE;
    let a = peer.volume_manager.lock().await.create_volume_any("fstemplate-a-root-raw", 3 * x).await.unwrap();
    put(&peer, a, 0, 0x5A, 4096).await;
    peer.volume_manager.lock().await.seal_volume(a, None).await.unwrap();
    let b = peer.volume_manager.lock().await.create_volume_any("fstemplate-b-root-raw", 2 * x).await.unwrap();
    put(&peer, b, 0, 0x5B, 4096).await;
    peer.volume_manager.lock().await.seal_volume(b, None).await.unwrap();

    let (purl, ph) = serve(peer.clone()).await;
    let (hurl, hh) = serve(here.clone()).await;
    let c = reqwest::Client::new();
    // The release-first pull: `a` by name.
    let r = c.post(format!("{hurl}/api/v1/volumes/pull")).json(&serde_json::json!({ "from": purl, "volume": "fstemplate-a-root-raw" })).send().await.unwrap();
    assert_eq!(r.status(), 202, "{}", r.text().await.unwrap());
    let mut pulled = None;
    for _ in 0..200 {
        if let Some(id) = by_name(&here, "fstemplate-a-root-raw").await {
            if here.volume_manager.lock().await.is_sealed(&id) {
                pulled = Some(id);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let pulled = pulled.expect("pulled and sealed");

    // #814: a pulled image golden is not this node's template debris. The
    // explicit orphan list and reclaim API must both leave it alone.
    let orphans: serde_json::Value = c.get(format!("{hurl}/api/v1/fstemplates/orphans"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(orphans["count"], 0, "pulled golden offered for reaping: {orphans}");
    let reclaimed: serde_json::Value = c.delete(format!("{hurl}/api/v1/fstemplates/orphans"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(reclaimed["count"], 0, "pulled golden deleted: {reclaimed}");
    assert_eq!(by_name(&here, "fstemplate-a-root-raw").await, Some(pulled));

    // Here: `b`'s name on a volume of its own, never sealed.
    here.volume_manager.lock().await.create_volume_any("fstemplate-b-root-raw", 2 * x).await.unwrap();

    let made = c
        .post(format!("{hurl}/apis/storage.storm.io/v1/replications"))
        .json(&serde_json::json!({ "metadata": { "name": "forge" }, "spec": { "from": { "engine": purl }, "what": ["goldens"] } }))
        .send()
        .await
        .unwrap();
    assert_eq!(made.status(), 201, "{}", made.text().await.unwrap());
    let mut last = String::new();
    for _ in 0..200 {
        last = c.get(format!("{hurl}/apis/storage.storm.io/v1/replications/forge")).send().await.unwrap().text().await.unwrap();
        if last.contains(r#""phase":"Synced""#) || last.contains(r#""phase":"Failed""#) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(last.contains(r#""items":{"total":2,"done":1,"failed":1}"#), "the pulled one held, the other refused: {last}");
    assert!(last.contains("fstemplate-b-root-raw") && last.contains("it is not sealed here: not overwritten"), "{last}");
    assert!(!last.contains("fstemplate-a-root-raw\",\"reason"), "the pulled one is no error: {last}");
    assert_eq!(by_name(&here, "fstemplate-a-root-raw").await, Some(pulled), "held, not copied again");
    ph.abort();
    hh.abort();
}
