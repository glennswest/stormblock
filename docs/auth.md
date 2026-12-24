# Who may call a node's API

A stormblock node's management API is not a status page. Anything that can
reach it can create, clone, seal and **delete** volumes, add and withdraw
exports, publish and unpublish releases, and re-point a synonym — and
re-pointing `boothost/<tag>` decides which image a machine boots at its next
power cycle. It listens on `0.0.0.0:9090` by default.

This page is what guards it (issue #107).

## The short version

**Closed by default** (v17.0.0). A node mints a token at boot, writes it to
`<data_dir>/api_token` (or `management.token_file`) mode `0600`, keeps it
across restarts, and requires it on every request:

```bash
curl -H "Authorization: Bearer $(cat /var/lib/stormblock/api_token)" \
     http://node:9090/api/v1/volumes
```

Anything else gets a 401 — with two kinds of exception: the health and
readiness probes, and **one write**, a machine claiming its own boot image
(`POST /api/v1/synonyms/boothost/<tag>/claim`), which is safe to leave open
because of what it cannot do (§ below). A node that must be open says
`require_auth = false`, and says so on every boot.

## What the settings mean

| setting | effect |
|---|---|
| `management.api_token` | The token, named in the config. Accepted for everything. |
| `management.admin_token` | When set, destructive verbs need **this** one and `api_token` is not enough. |
| `management.token_file` | Where a minted token is kept. Defaults to `<data_dir>/api_token`, then `/etc/stormblock/api_token` if `/etc/stormblock` is a directory; with neither, the token is kept in memory only. |
| `management.require_auth` | Unset or `true` — required, minting one if there is none. `false` — deliberately open. Unset with nowhere to keep a minted token: closed anyway, with a token held in memory only, and a warning; `true` in that case fails startup. |

`$STORMBLOCK_API_TOKEN` and `$STORMBLOCK_ADMIN_TOKEN` are read when the config
names neither.

`require_auth = true` with nowhere to keep a token — no `token_file`, no
`data_dir`, no `api_token` — **fails startup**. Left unset, the same node
closes with an in-memory token nothing else can present, rather than stop a
node booting over its own config. Falling back to open is the one thing
neither may do.

`$STORMBLOCK_TOKEN_FILE` tells the CLI where a local token is; the CLI
(`image build --engine http://127.0.0.1:…`) reads it, then
`/etc/stormblock/api_token`, then `/var/lib/stormblock/api_token`, and only
ever presents a minted token to an engine on its own machine.

### Destructive verbs (#274, stormcos#250)

On a stormcos node the node token is mounted read-only into every engine
caller, so it cannot be what decides whether a drive is formatted. Since #274
(owner's choice **B**), the node token covers the **ordinary** verbs, and a
**destructive** one needs the **admin token** or a **Kubernetes bearer** that
a SubjectAccessReview allows. `serve::api::classify` decides which is which.

**Ordinary**, on the node token:
- reads;
- creating, cloning and attaching volumes;
- deleting a volume that is unsealed and is no template;
- detach-like DELETEs: a volume's attach, an export, a LUN, a rebuild, a
  drain, a scrub, a StormFS pin, and `/v1`'s volumes, snapshots and group
  snapshots, which a CSI controller deletes as Kubernetes objects go.
- a blob's delete and an upload session's abort (`DELETE
  /api/v1/blobs/sha256:<hex>`, `DELETE /api/v1/blobs/uploads/{id}`, #732):
  the registry's garbage collection deletes blobs as a CSI controller
  deletes volumes; a blob is put again by the next push of it.

**Destructive:**
- a scrub's repairs an operator asks for (#160): `POST
  /api/v1/volumes/{id}/scrub/repair` (a chosen leg written over the others)
  and `…/scrub/repair-parity`; asking for a scrub is ordinary;
- formatting a drive that was offered (#154): `POST
  /api/v1/drives/{id}/format`;
- slabs: `POST /api/v1/slabs` (format), `DELETE`, and a GC that is not a dry
  run;
- a live mirror of a volume to another engine (`POST
  /api/v1/volumes/{id}/mirror`, #295): it sends the volume's bytes off this
  engine; stopping one is ordinary;
- arrays: create, delete, release to another engine (#296), grow (#318), and members
  added, failed or replaced;
- spares;
- forge on and off (`PUT`/`DELETE /api/v1/forge`), back to the node's
  default (`POST /api/v1/forge/default`, #290), and forge's trust
  (`PUT`/`DELETE /api/v1/forge/trust`, #381);
- a release erase asked or cancelled (`POST`/`DELETE /api/v1/release`, #291);
- pruning rollback copies (`POST /api/v1/rollback/prune`, #565);
- every verb but `GET` under `/api/v1/stormdist` (#442): a restore writes and publishes goldens; roots and catalogues are what a backup keeps;
- the pallet verbs that write a partition table (`gpt`, `convert`, `prune`,
  `adopt`);
- building or converting an image (`POST /api/v1/images/build`,
  `/api/v1/images/convert`, #393): it writes as the engine's user, and only
  into the images directory or onto a ublk device this engine attached;
- an emulated drive's fault (`/emulate`);
- deleting a sealed volume (a golden, a blank, a snapshot) or a template;
- sealing or unsealing;
- writing files or a tar into a filesystem;
- `?repair=true` on an fsck and `?apply` on a trim;
- a boot intent;
- a machine's TPM mark (`PUT`/`DELETE /api/v1/boothost/{name}/tpm`, #216);
- a golden from a VM's disk (`POST /api/v1/goldens`, resource `goldens`, verb
  `create`) and a ticket for one (`POST /api/v1/goldens/{name}/ticket`,
  `update`) (#143): an off-node builder calls these with its own
  ServiceAccount's bearer;
- every other `DELETE`.

**Open to a ticket** (#143): `GET /api/v1/goldens/{name}/content?ticket=…`
answers with no credential and checks the ticket itself. A ticket comes from
the two golden verbs above; it reads that one sealed golden (Range included)
until it expires (an hour by default, a day at most), and the engine keeps
only its hash, in memory. It is how forge pulls a golden without holding a
credential for the node.

**The admin token** is never under `/run/stormblock`, which every service
mounts. It comes from `management.admin_token` or `$STORMBLOCK_ADMIN_TOKEN`.
Without either, it is read from, or minted at boot into,
`management.admin_token_file` (default `/run/stormblock-admin/admin_token`,
mode 0600, in a directory of mode 0700). With nowhere to write it, it is
held in memory, and the node says so.

**A Kubernetes bearer** (what stormconsole sends for a destructive request,
stormconsole#82) is checked against the apiserver in `[management.kubernetes]`
(`api_url`, `ca_file`, and `token_file` for the engine's own credential, which
may create `tokenreviews` and `subjectaccessreviews`, as
`system:auth-delegator` may). A `ca_file` that cannot be read yet (a first
boot, before stormcert has written `/etc/stormcert/ca.crt`) is "not yet",
never "off" (#430): a review meanwhile is a 503 naming the file, the file is
read again at the next review, and Kubernetes auth comes up with no restart
(one WARN while it waits, one INFO when it is read). Only a node that names
no apiserver at all refuses a Kubernetes bearer with the 401
`this node reviews no Kubernetes bearer`.

1. **TokenReview:** who is it?
2. **SubjectAccessReview** for that user. The group is `storage.storm.io`;
   the resource is the path's first segment after `api/v1/` (or `/v1/`,
   `/serve/v1/`, `apis/storage.storm.io/v1/`: `volumes`, `slabs`, `arrays`,
   `forge`, …); and the name is the next segment. The verb is **`destroy`**
   for every destructive call (#382), a verb no role holds but one granted
   all of `storage.storm.io`. So a role that may create, update, delete its
   own volumes or clone can never format a slab, delete a golden or switch
   forge. One exception, from #143: making a golden from a VM's disk and a
   ticket for it (`POST /api/v1/goldens`, `…/{name}/ticket`) are `create` on
   `goldens`, the one permission a golden builder's ServiceAccount holds.
   And from #555: `PUT /api/v1/forge/trust` is `settrust` on `forge`, the verb
   forge's stormcert is granted. Not `update`, which every `storage-user` holds:
   this sets the CA and the bootstrap token handed to every booting node. So
   stormcert can give forge its trust, and can neither take it away
   (`DELETE`, `destroy`) nor turn forge off.

**On a cluster worker (#557)** there is no apiserver on the node, and its own
`sa-token.key` is not one the cluster holds. While the node is a worker,
stormcluster keeps `engine-cluster.json` beside the engine's token
(`[management.kubernetes] cluster_record`, `$STORMBLOCK_KUBE_CLUSTER_RECORD`),
0600, written by rename:

```json
{"api_url": "https://192.168.16.96:7443", "ca": "<the cluster's CA, PEM>", "token": "<the token the cluster issued this engine>"}
```

It is looked at on every review, so a join, a renewal or a release needs no
restart, and answers from before a change are forgotten. Gone, reviews go back
to `api_url`. There and not usable (no token, no CA, not https), nothing is
reviewed and the call gets 503, naming the file. While the cluster cannot be
reached, the call gets 503 too. Only the admin token works then.

When the node's own apiserver cannot answer and no record is there, the 503
says so: `… (asked this node's own apiserver: there is no cluster record at
/etc/stormcert/engine-cluster.json, which stormcluster writes when the node
joins a cluster as a worker)`. On a worker that is the cause: on 12.69 the
cluster's apiserver lacked the grant to issue a worker's tokens (stormcos#838),
so stormcluster wrote no record and the worker's release got this 503.

The release's `storage-admin` ClusterRole allows these; `storage-viewer`
does not. The outcomes:
- a valid bearer that is not allowed: **403** with the apiserver's reason;
- an invalid bearer: **401**;
- the apiserver unreachable: **503**;
- no apiserver configured: **401**.

Answers are cached for a minute per bearer, resource, verb and name.

**Ordinary verbs take a reviewed bearer too** (#382, owner's (A) on
stormcos#241). A caller from another node (vmimages placing an image,
stormcentral's test Jobs) presents its own ServiceAccount's token instead of
a shared secret. The review is the same, with the ordinary verb:

| request | verb |
|---|---|
| GET or HEAD of an item | `get` |
| GET or HEAD of a collection | `list` (`watch` with `?watch`) |
| POST to a collection | `create` |
| an ordinary DELETE (a detach, an export, a volume that is no golden) | `delete` |
| anything else (clone, attach, seal of nothing, …) | `update` |

stormcos's roles, then:
- **`storage-admin`** (`*`): everything, `destroy` included.
- **`storage-user`** (`get`, `list`, `watch`, `create`, `update`, and
  `delete` once stormcos#557 adds it): reads, creates, clones and attaches,
  removes what it created itself (below), and is refused every other
  destructive call.
- **`storage-viewer`** (`get`, `list`, `watch`): reads.

**What a caller created is its own to remove** (#422, the owner's option 1
on stormbootx-test#2). The engine records who made each volume (a create, a
clone, an import), each synonym and each host record (its `boothost/`
synonym), with the request body's `labels` (such as `storm.io/test-run`), in
`<data_dir>/creators.json`; a boot claim's host golden, its `hostgolden/`
synonym and its boot clone are recorded as the host's creator's. `GET` of a
volume, a synonym or a host says `creator` and `labels`. Then, for a
**Kubernetes bearer**, a volume's delete or detach, a synonym's delete and a
host's delete (`DELETE /api/v1/boothost/{name}`, #416) are reviewed as
`delete` when the bearer is the object's recorded creator, and as `destroy`
otherwise: anyone else's object, and every object with no record (all made
before this), needs storage-admin. The audit line says `verb: delete` and
`reason: its own: created by …`. The node and admin tokens are not touched
by this. Losing the record only makes a delete need storage-admin again.

**Namespaces (#408, stormcentral#642).** A volume belongs to a namespace:
`stormcos` (the default, every volume made before this) or a family's
(`nana`, …), a Kubernetes namespace on forge's apiserver. A Kubernetes
bearer's review of a volume is asked **in the volume's namespace**
(`resourceAttributes.namespace`): the one `?namespace=` names, else the
volume's the path names, else the one a create's, clone's or import's body
names, else `stormcos`. So a RoleBinding in `nana` grants `nana`'s volumes
and nothing else, and a ClusterRoleBinding (stormcos's `storage-admin`,
`storage-user`) still grants every namespace. A listing (`GET
/api/v1/volumes`) is reviewed cluster-wide first; a bearer refused that is
asked per namespace and shown the namespaces it may list. Everything that is
not a volume (slabs, drives, forge, …) is node-wide and reviewed with no
namespace. The node and admin tokens are not namespaced. A namespace's quota
(`PUT /api/v1/namespaces/{ns}/quota`) is destructive.

A bearer that does not review is 401, a denied one 403. With no
`[management.kubernetes]` a bearer that is not a node or admin token is no
credential at all, as before. The node token and the admin token are
unchanged.

**`admin_gate = "audit"`** (or `$STORMBLOCK_ADMIN_GATE=audit`) is for rolling
this out. The node token still gets through destructive verbs, and each such
call is logged as one `enforce` (the default) would refuse.

**Audit.** Every destructive call, refusals included, is one JSON line in
`management.audit_log` (default `<data_dir>/audit.log`) and in the log:

- `who`: `admin-token`, `node-token`, `kubernetes:<user>`, `unknown-bearer`
  or `none`;
- `method`, `path`, `resource`, `verb`, `target`;
- `decision`: `allowed`, `allowed-audit-only` or `refused`, with the reason;
- `status`: the response's status code.

### What stays open

* `GET /api/v1/health` — the question "is the thing at this address an
  appliance at all". An initramfs asks it of every candidate address DHCP gave
  it, before it has any credential; a 401 there is indistinguishable from "not
  an appliance" and drops a booting node to a shell. It answers name,
  version and whether a token is required, plus two counts read without a
  lock (the worst RAID set's state, #252; the extents a flow-over still has
  to move, #260): what a supervisor holding no token needs to tell a settled
  node from one still busy.
* `GET /api/v1/version` — the version and the commit the binary was built
  from (#466), both already on health: what stormcentral compares to see that
  forge's engine changed. Two constants, nothing about the node's state.
* `/serve/v1/health`, `/serve/v1/ready` — supervisor probes, and the same two
  under the deprecated `/mk/v1` prefix. `health` says the node's
  `[serve] allow_any_host` (#212): a policy, nothing about a volume.
* `GET /api/v1/health` also carries `metadata` (#587): whether the volume
  record is kept (`ok`) and which slabs are `stale` or `short`, by slab id.
  The state of the node's bookkeeping, nothing about a volume; the full
  report, `/api/v1/slabs/durability`, needs a token.
* `GET /debug/stalls`, `/debug/tasks`, `/debug/threads`, `/debug/locks` —
  what the engine is doing when its API stops answering (#269). Read-only,
  no volume data; a node has no ssh and the supervisor asking holds no node
  token. Open does not mean all of it (#283): without the node or admin token
  (or a node-CA client certificate) a request in flight is its method, age
  and route family (`/api/v1/volumes/…`, never an id, a name or a boothost
  tag), a remote slab's flushes are named by transport, the watchdog's
  reports are their open summary, and threads have no kernel stacks. A task
  dump pauses the runtime it traces, so `/debug/tasks` takes one at a time
  and answers from it for 5 s.
* `POST /api/v1/synonyms/boothost/<tag>/claim` — the boot claim, matched
  exactly (one method, that namespace, one path segment). The re-point beside
  it, `PUT /api/v1/synonyms/boothost/<tag>`, is what decides what a machine
  boots, and it is guarded like everything else.
* `GET /api/v1/synonyms/boothost/<tag>/intent` and
  `POST /api/v1/synonyms/boothost/<tag>/installed` — the boot intent's read
  and the install report (#148), matched the same way. The read answers one
  word about the tag asked; the report can only lower `install` to `local`,
  and only for the clone a claim handed out under that `install`. Setting the
  intent, `PUT …/intent`, needs the token — the admin token when one is
  configured, since `install` lays the machine's system half again (its data
  half is kept, #311).
* `GET /api/v1/synonyms/boothost/<tag>/command` and
  `POST /api/v1/synonyms/boothost/<tag>/command/done` — the machine's pending
  command, read by stormbootx at every boot and reported done (#494,
  stormbootx#167), matched the same way. The done can only clear the command
  it names and record its text. Putting one, `PUT …/command`, is the admin's:
  `install` and `format` are among the verbs. The command's `sig` is
  stormbootx's to check (Ed25519 over `stormbootx-command
  v1\n<host>\n<id>\n<command>\n<args>\n<issued>\n`); the engine stores it as
  given.

Everything else needs the token, `/metrics` included: a scrape names this
node's volumes and says how full it is, which is a read of its state rather
than a question about whether it is alive. Prometheus presents a bearer token
like any other client:

```yaml
scrape_configs:
  - job_name: stormblock
    authorization:
      credentials_file: /var/lib/stormblock/api_token
```

## Why a token is minted rather than baked in

A token in an image is shared by every node that boots that image, and a node
image is exactly what this fleet ships. So the node makes its own, at boot, and
writes it where something else on that machine can read it — which is the whole
requirement for the case that matters: a registry talking to the engine on the
same box.

That has a consequence worth stating. **A minted token is local.** It
identifies a caller to *this* node, and presenting it to a peer authenticates
nothing, because the peer minted its own. A cluster therefore shares one
`management.api_token` across its nodes, which is how a cluster is configured
anyway, and only that shared token is presented outward — cluster replication
and migration handoffs, `image build` reading a golden off an appliance, and
`boot-claim`, which also takes `--token`.

## The boot claim: the one open write (#107)

A machine claims its boot image before it has any credential — stormbootx is
firmware on a USB stick, and the initramfs a stage later is no better placed —
so that one verb has to be open. The owner's decision (2026-09-25) was to make
it safe by what it **cannot** do rather than by who calls it:

1. **Each host has its own sealed golden.** A host is known by its DNS name;
   its SMBIOS serial and MACs are aliases, and a claim by an alias is a claim
   of that host (#199, `/api/v1/boothost`). `boothost/<name>` is the host's
   *assignment* — the release stormcentral points it at. The claim keeps
   `hostgolden/<name>`: a sealed copy-on-write clone of that release, owned by
   the host (metadata only; it costs nothing until the assignment changes).
   Below, *tag* is the host's name, whichever alias it claimed as.
2. **A tag seen for the first time** takes whatever `boothost/default` names,
   and is pinned to it: `boothost/<tag>` is created then, so moving the default
   later does not move a machine that already has an image (stormbootx#15).
   **Universal boot (#200):** a machine with no name claims `boothost/default`
   itself and carries its first NIC's MAC (`?mac=` or `{"mac": …}` — the only
   thing a boot claim reads). The MAC is the host it is an alias of, or else
   the provisional host `mac-<12 hex>`, made on its first claim with the MAC
   as its alias; from there it is an ordinary tag, with its own golden. A
   claim of `boothost/default` without a MAC is a 400: tag `default` would be
   one boot clone for every machine, each claim releasing the clone the last
   machine is running on. Naming it is the #199 rename; the golden is kept.
   **A name from DNS (#204):** a claim of a name no host has carries `mac`
   and `serial` too. The MAC's host, or the host an operator made that serial
   an alias of, is the machine: a provisional one is renamed to the claimed
   name (old name kept as an alias), and a named one gains the claimed name as
   an alias. Neither: a new host from the default, its MAC its alias. A claim
   can therefore rename a provisional host or add an alias: no more than the
   claim of a known MAC by `default` already reaches, and never onto a name
   another host holds.
3. **Every boot is a fresh clone** of the host's golden (`boothost-<tag>`), and
   **every earlier clone of that tag is released** (#127) — each one that is
   not inside the grace protecting the firmware → initramfs double claim (#97,
   `STORMBLOCK_CLAIM_GRACE_SECS`, 600 s), not named by a synonym, not sealed,
   and a clone of something the tag has booted. Its export goes first. So a tag
   holds at most this boot's clones; the claim response lists what it
   `released` and what a guard `kept`. Nothing written to the image survives a
   reboot; a machine's state lives in its data volumes.
4. **The claim takes no options** (apart from `mac`, and `serial` on a claim by name, #204). Whatever the body says — a name to bind, a
   namespace, a size, `unsealed_ok` — is ignored in the `boothost` namespace.
   It can only hand tag X a fresh clone of X's own golden, and it refuses an
   assignment that is not sealed.
5. **Re-imaging X** is an authenticated re-point of `boothost/<tag>`. The next
   claim makes X a new golden; the old one is deleted once nothing is cloned
   from it (its last boot clone goes at the next boot).
6. **A machine's own host secret** (#247; owner's decision A) is how a node
   re-points itself without a copy of the appliance's node token:
   - **Minting:** every boot claim of host X answers `host_secret`, new each
     claim; the last one is the one that works. The appliance keeps only its
     SHA-256 on the host record and never shows it.
   - **What it authorises,** for X alone:
     - `PUT /api/v1/synonyms/boothost/X` to a **sealed** volume (no URI, no
       unsealed volume: 403);
     - `POST …/boothost/X/rollback`;
     - `PUT …/boothost/X/intent` with `local` (`install` stays the admin's:
       403).
   - **Everything else** is an unknown bearer: another host's boothost, any
     other verb, any other route. That is a 401.
   - **Audit:** every call made with it is in the audit log as
     `host-secret:X`.
   - **On the node:** `boot-claim` writes it to
     `/run/stormblock/host-secret.json` (`{appliance, host, secret}`, 0600).
     `adopt-ublk` keeps it in the engine's data directory, and so in the
     state volume, and puts it back in `/run` on a boot from the local disk,
     which claims nothing. stormupdate reads it there.

So the worst a caller that is not machine X can do by claiming as X is get
X's image. Until a claim is bound to the host itself — a host key recorded on
first use, a TPM, or mutual boot auth (stormcos#35) — the tag is the binding.
The boot clone is attached read-write, and that is decided (#193, option C,
2026-10-13): the image the decision on #107 protects, the sealed golden, is
never written; each boot's clone is a fresh copy-on-write clone, released by
the next claim. Within a boot, a node with a disk writes nothing in place on
the clone (its slabs are quarantined from the handover: a write is a
copy-on-write onto the local disk, #239); what writes the clone is
stormuefi's boot ladder (`tries_left` in its GPT attributes, meant to be
written) and a diskless node, whose clone is discarded at the next claim. A
read-only clone with a per-boot overlay volume is the shape to build if a
diskless node ever needs an untouched clone (forensics after a failed
boot).

The claim answers with `host` (`name`, `claimed_as`, `aliases`),
`host_golden` (`volume`, `minted`, `collected`) and `claimed_from.release`
beside the usual `volume` and `attach`, and `timing` (`total_ms`,
`steps_ms`: `wait`, `host_golden` or `host_golden_made`, `boot_clone`,
`released`, `attach`; #424), which the appliance also logs once per claim.
Claims for different machines run at once; two for one host take turns. A
claim runs to its end even when the machine stopped waiting for it.

The claim also answers `intent` (below).

## Boot intent (#148, stormbootx#11)

Beside `boothost/<name>`, each host carries an intent that its boot agent
reads *before* it claims:

| intent | stormbootx does | then |
|---|---|---|
| `auto` (never set) | claims and boots the image | |
| `install` | claims and boots; the initramfs installs over the local disk: its system half laid again, its data half kept (#311), or a fresh layout on a disk with no data slab | once the flow-over is done and the disk boots on its own, the node reports it laid and the intent becomes `local`; the first boot off the disk reports it booted (#220) |
| `local` | boots the local disk at once: no claim, no clone | |
| `fresh` (#754, stormbootx#262) | wipes the drives the install takes (never its own boot media), then claims as for `install` | `install` in every other way: the claim reply says `intent: install` with `fresh: true` (an initramfs before this writes no ticket for a word it does not know), failures are recorded, and once laid the intent becomes `local`, so a reboot never wipes twice. An older stormbootx reads `fresh` as `auto`: it claims and wipes nothing |

```
GET  /api/v1/synonyms/boothost/<name>/intent      → {host, intent, updated_at}   open
PUT  /api/v1/synonyms/boothost/<name>/intent      {"intent": "install"|"fresh"|"local"|"auto"}  admin token
PUT  /api/v1/synonyms/boothost/<name>/install-config   the YAML (#459)       admin token
PUT  /api/v1/volumes/{id}/secret        {"secret": true} (#74, one way)        admin token
GET  /api/v1/synonyms/boothost/<name>/install-config   the YAML              admin token (it carries secrets)
DELETE /api/v1/synonyms/boothost/<name>/install-config                       admin token
POST /api/v1/synonyms/boothost/<name>/installed   {"volume": <boot clone id>, "stage": "laid"|"booted"|"failed"|"formatting", "reason"?}  open
GET  /api/v1/synonyms/boothost/<name>/command     → the pending command, or 404 {next_id, last_done}   open
PUT  /api/v1/synonyms/boothost/<name>/command     {"command", "args", "id"?, "issued"?, "by"?, "host"?, "sig"?}  admin token
POST /api/v1/synonyms/boothost/<name>/command/done   {"id", "result"}   open
```

`<name>` resolves like a claim: the host's name or any alias — a machine that
booted the default reads under its MAC's 12 hex digits, which still reaches it
after a rename. A machine nobody has heard of is a 404; stormbootx reads any
doubt (404, error, unknown word) as `auto`, so the intent can never keep a
machine from booting. The intent lives on the host record in `synonyms.json`
and moves with a rename.

**One request, one install.** A claim served while the intent is `install`
records its boot clone (the later of firmware's and the initramfs's claims
wins) and answers `intent: install`. `boot-claim` then writes
`/run/stormblock/install.json`; the initramfs survey takes the local disk with
force (an explicit `rd.stormblock.assimilate=off` still says no); `boot-local`
carries the ticket in the handover record; and the adopting engine, once the
flow-over has moved every extent and `local-boot` has laid the ESP and boot
pallets and judged the disk bootable, posts `…/installed` with that clone's id
and `stage: laid` (no stage, from an engine before #220, means the same),
retrying for an hour. Only that clone's report resets the intent: any other
is a 409 and changes nothing. Setting the intent clears it, so an install
that began before a request never answers for it. Until it lands, the intent
stays `install` and the next power cycle installs again.

**The install is proven by the first boot off the disk (#220; owner's
decision A).**
- **Laid:** the `laid` report sets the intent to `local` and records the
  host's `install` as `{state: laid, clone, laid_at}`. That is still the
  installer's session, and nothing has booted from the disk yet.
- **Left for the next boot:** the adopting engine then leaves
  `<data_dir>/install-report.json` (`laid`), which the state volume carries
  onto the disk.
- **Booted:** the next boot that runs from local slabs alone (no claim, no
  flow-over) posts `stage: booted` for the same clone. The record becomes
  `{state: booted, booted_at}`, and the file is rewritten `reported`, or
  `refused` with the appliance's answer. If the appliance cannot be reached
  within the hour, the file stays `laid` for the boot after.
- **Refusals:** a `booted` report for a clone the install was not laid from,
  or after a new install request, is a 409.
- **A disk that never boots** stays `laid`. Nothing retries on its own;
  stormcentral waits for `booted` and surfaces one that stays `laid`.
- **Failed (#574):** an install that cannot finish says so, rather than
  leaving the installer to time out: the flow-over stopped (too many
  failures), extents are still on the appliance at its end, the validation
  failed, or the laid disk does not boot on its own. The node posts
  `stage: failed` with a `reason`; the host's `install` reads `{state:
  failed, clone, failed_at, reason}` (kept apart from the progress record, so
  an older engine reading `synonyms.json` skips it). The intent stays
  `install`, so the next power cycle installs again; a `laid` report or a new
  request clears it. Same refusals as `laid`: only the clone claimed under
  the request, a no-op when no install is requested.
- **Where it shows:** the record is on `GET …/<name>/intent` (`install`) and
  `GET /api/v1/boothost/<name>`.

**Aliases do not widen the claim.** An alias only lets a machine reach the host
it has been *told* it is; nothing becomes an alias by itself, two hosts never
share one (a conflict is refused, naming both), and setting aliases or renaming
a host needs the token. A rename keeps the host's assignment, golden, history
and clones — the old name stays an alias unless `keep_alias: false`, and
clones and goldens made under it are still collected.

**Callers that must now present a token.** An audit on 2026-09-25 found most
of the engine's outside clients sending none; each has an issue: stormcentral
#30, stormcos #89 (also: where a node keeps its token), stormconsole #30,
stormdrive #14, stormvm #44, stormcos_qa #19, rustkube-node #66,
stormblock-csi #20 (manifests), stormblock-registry #40 and stormstorage #12
(token paths), vmcloud-image-operator #7. Inside this repo, cluster heartbeat,
join and Raft present the cluster's shared token, and the `ci-*.sh` scripts
give their engines one.

## Boot-chain attestation and the TPM mark (#216, stormcert#23)

stormcert's `require.attestation` asks the engine whether a node booted what
the platform handed it. Two things on the host record answer it, and the
machine can write neither:

**The TPM mark**, `tpm: required | none`, per machine (owner, 2026-09-28: some
machines have no TPM). `required`: a TPM 2.0 quote is mandatory and the boot
chain alone is refused. `none` or unset: the boot chain suffices. It is set by
the platform or an admin, typically as the machine joins the fleet (a machine
may be marked before its first claim), and never by the node: setting it is
destructive in the sense above, so the node token cannot downgrade a machine.

```
PUT    /api/v1/boothost/<name>/tpm   {"tpm": "required"|"none"}   admin token / SAR update boothost
DELETE /api/v1/boothost/<name>/tpm                                admin token / SAR delete boothost
```

**The last boot claim.** Every boothost claim records, on the host, what the
engine served: the boot clone and when, what the machine claimed as, the host
NQNs the clone was bound to (#210), the host golden, the golden
`boothost/<name>` assigned and that assignment's version. The machine causes
the record by claiming; it supplies none of it.

```
GET /api/v1/boothost/<name>/attestation
→ {host, aliases, tpm: required|none|unset, tpm_set_at,
   requires: boot_chain|tpm_quote, claimed, host_nqns,
   clone:       {id, name, present, sealed, parent, claimed_at, claimed_as},
   host_golden: {id, name, present, sealed, parent},
   golden:      {id, name, present, sealed, synonym, assignment_version,
                 assigned_now, label, digest, release: {version, digest, created_unix}},
   chain: intact|broken|none, problems: [...]}
```

Each link is checked when it is read: the clone exists, is unsealed and is a
clone of the host golden; the host golden is sealed and a clone of the golden;
the golden is sealed. `assigned_now` says whether `boothost/<name>` still
names that golden (false after a re-image the machine has not booted yet; not
a broken chain). `digest` is the one recorded when the golden was published as
a release here (`POST /api/v1/releases`), and absent otherwise: the engine does
not compute one. Who *built* the golden is not recorded by the engine; what it
can say is that the golden is sealed and is what `boothost/<name>`, which only
an authenticated caller sets, assigned.

**By name only.** An alias (a serial, a MAC) is a 404 naming the host. The name
is the machine's DNS name, which is its Kubernetes node name, so stormcert
matches a CSR's `system:node:<name>` to `boothost/<name>` exactly.

**Who may read it.** The node or admin token, or a **Kubernetes bearer** whose
SubjectAccessReview allows `get` on `storage.storm.io` `boothost` named
`<name>` — so stormcert reads with its own ServiceAccount (a Role with
`resources: [boothost], verbs: [get]`), not a copy of the node's token, and
`[management.kubernetes]` must be set on the engine. That bearer reaches
nothing else. Over plain HTTP any bearer crosses the wire in the clear (#203):
serve the API with `management.tls_cert`/`tls_key`.

**What it does not prove.** That the machine asking for a certificate is the
one that claimed. Until a claim is bound to the host itself (stormcos#35) the
tag is the binding: anything that reaches the open claim can claim as a
machine, which hands it that machine's image and moves this record. Stage 2
(a TPM quote) is not built here.

## The data path: who may connect over NVMe/TCP

This document is about the management API. Who may *connect* to a volume over
NVMe/TCP is a separate door with its own answer: a volume is served to the host
an attach names, from a subsystem of that host's own, optionally behind a
DH-HMAC-CHAP secret and TLS (#822; `POST` and `DELETE /api/v1/nvme-hosts` are
the admin's); the shared subsystem admits no host by default; a golden
is only ever served write-protected to a named host. A boot claim's clone is
served to that machine's NQNs alone. See [nvme-access.md](nvme-access.md)
(#210).

## TLS

The token is a bearer credential: on plain HTTP it is readable by anything on
the path, and replayable. `management.tls_cert` and `management.tls_key` turn
the same listener into HTTPS (rustls). `adopt-ublk` does this too, from its
`--config`. A node that is reachable from anywhere but its own machine wants
both. On stormcos these are the node's stormcert serving pair (its name, its
address, 127.0.0.1) from tier-0 (stormcos#81's rule: every API on a node is
TLS from a stormcert pair).

**A client certificate is a credential (#203).** With
`management.tls_client_ca` (the node CA, PEM), the listener asks every client
for a certificate and verifies it against that CA:

| the client presents | result |
|---|---|
| a certificate the node CA issued to a named forge client (`CN=forge-client:<name>`, #772) | **its scopes' calls only**, each reviewed (below); never the node token's tier |
| a certificate the node CA's CRL (`tls_client_crl`) revokes | **no credential** (401) |
| a node-CA certificate on the live list `storm-block/stormblock-revoked-clients` (#773), or a credential certificate (`O=stormcentral:credential`) while the list cannot be read | **no credential** (401); see "The live revocation list" |
| a certificate the node CA issued | the **node token's tier**: every ordinary verb and attestation reads, with no token on the wire. A destructive verb still needs the admin token or a reviewed Kubernetes bearer (#274); with `admin_gate = audit` it is allowed and recorded. The audit log names it `client-cert:sha256:<16 hex>`. With `[management.kubernetes]` set and one subject CN, its destructive verb is **reviewed** instead (#731, below). |
| a certificate forge's CA (`tls_admin_ca`) issued, whose one subject CN is in `tls_admin_subjects` (#453) or valid for a name in `tls_admin_names` (#379), not revoked by `tls_admin_crl` | the **admin token's tier**: every verb, destructive ones included. The audit log names it `client-cert-admin:<name>:sha256:<16 hex>`. |
| a certificate forge's CA issued to any other name (an enrolled node's, stormcert#78) | **a forge node** (#383): it may read a sealed volume's content (`GET /api/v1/volumes/{id}/content`) and a release's manifest (`GET /api/v1/releases/{v}/manifest`), nothing else (401). What a node pulls its kernel's optional images with. The request log names it `forge-node:sha256:<16 hex>` |
| a certificate forge's CRL revokes | **no credential** (401, as with no certificate) |
| a certificate from any other CA | refused in the handshake; no HTTP answer at all |
| no certificate | as before: the token, or a public probe (`/api/v1/health`) |

A certificate is asked for, never required, so a kubelet probe and a caller
that has only the token still connect. A caller holding both a certificate and
a bearer is judged by the bearer when the bearer is the admin token or a
Kubernetes token (a destructive verb is reviewed as that bearer), and by the
certificate otherwise.

**Forge's certificates as admin (#379, stormcentral#416).** On a node
stormcentral runs as a second forge, the engine's admin token cannot be read
off the node and nothing is handed over by hand. Instead stormcentral enrols
with forge, and forge's CA signs its certificate.
- **Configuration:** `tls_admin_ca` names forge's CA, and `tls_admin_crl`
  forge's CRL (PEM or DER, re-read when it changes). Who is admin:
  - `tls_admin_subjects`: subject CNs (#453), e.g. `["stormcentral"]`. This is
    how a forge **client** certificate is named: stormcert#117 signs it with
    no subjectAltName at all (`CN=stormcentral`, `O=stormcentral:checks`, the
    name a node's apiserver reads it by). The certificate must have exactly
    one CN, matched whole. A `system:` CN (a node's, `system:node:*`) is never
    admin, even when listed.
  - `tls_admin_names`: SAN DNS names (#379), for a server-style
    certificate.
- **Verification:** a certificate is checked against forge's CA **alone**,
  for client auth, with the CRL at the end-entity (an unknown status is a
  refusal).
- **Defaults:** no subjects and no names listed means no certificate is admin. No CRL means a
  revoked certificate stays admin; both are said at start.
- **The node CA's certificates** are checked against the node CA alone, and
  keep the node token's tier.

**A node-CA certificate RBAC makes admin (#731, stormcentral#1676).**
stormcentral's credential on a forge is a client certificate from the node's
own cluster CA, `CN=stormcentral, O=stormcentral:forge` (signer
`kubernetes.io/kube-apiserver-client`, approved by stormcert's Policy,
stormcos#1553); its retention passes delete. The node CA is the first
certificate of the apiserver's `--client-ca-file` (stormcos#572), so the
apiserver authenticates that certificate as a user. The engine asks about
the same user:
- **Who:** the user is the subject's one CN, the groups every O, plus
  `system:authenticated`, as kube-apiserver's x509 authenticator reads it.
  No CN, two CNs or an O that is not a string: no identity, the node token's
  tier as before.
- **What is asked:** a destructive call is a SubjectAccessReview to
  `[management.kubernetes]`'s apiserver for that user and those groups, the
  verb and `storage.storm.io` resource the path names (in the volume's
  namespace when it has one), as for a bearer, with no TokenReview. Cached
  for a minute per user, groups and question.
- **Answers:** allowed → served; the audit log names it
  `client-cert-kubernetes:<user>:sha256:<16 hex>`. Denied → 403 with the
  apiserver's reason. The apiserver unreachable → 503. With
  `admin_gate = audit` a refusal is let through and recorded
  (`allowed-audit-only`), as for the node token.
- **Who grants it:** RBAC, e.g. `storage-admin` bound to group
  `stormcentral:forge` (stormcos). No list in the engine's config and no
  second CA.
- **Without `[management.kubernetes]`:** nothing is reviewed; the node
  token's tier, as before. The ordinary verbs are never reviewed: a
  node-CA certificate holds them already.

### The live revocation list (#773)

stormcentral's named credentials (stormcentral#1996: `CN=sc-cred-<name>`,
`O=stormcentral:credential`) are named clients here (#772: scoped, reviewed,
refused with no node-CA CRL). They are issued through the apiserver's CSR
API (signer `kubernetes.io/kube-apiserver-client`), by the node CA's key but
not by stormcert, so stormcert's CRL (`tls_client_crl`) never lists one, and
deleting the CSR revokes nothing. stormcentral revokes one by writing its
SHA-256 (of the DER) into a ConfigMap:

```yaml
apiVersion: v1
kind: ConfigMap
metadata: {name: stormblock-revoked-clients, namespace: storm-block}
data:
  3f2a…c901: "drive-tool, revoked 2026-12-03T22:10Z"   # key: the hex digest, any case
```

It is `storm-block/stormblock-revoked-clients` (stormblock's own
namespace on stormcos) unless `[management.kubernetes] revoked_clients =
"<namespace>/<name>"` says otherwise; the issue's `storage-system` exists
nowhere in stormcos. The engine reads it through `[management.kubernetes]`
every 30 s, so a revocation takes effect within a minute, on open connections too (it is
checked on each request). A node-CA certificate the list names is **no
credential**: dropped before any tier is decided, so a request with nothing
else answers **401**, and a bearer sent beside it is judged by itself. A
named forge client (#772) on the list answers 401 (`… is revoked: it is on
storm-block/stormblock-revoked-clients`), noted in its record.

A missing ConfigMap is an empty list. When the list cannot be read (no
`[management.kubernetes]`, the apiserver not answering) and no good read is
younger than 90 s:
- a **credential** certificate (`O=stormcentral:credential` or a CN
  `sc-cred-…`) and a named forge client are **no credential** (401): whether
  they were revoked cannot be told;
- the node CA's other certificates (stormcert's pairs, the kubelet's) are
  checked against the last list read and otherwise taken. On a stormcos node
  the apiserver runs on volumes this engine serves; refusing them would keep
  it from starting.

Health says the list's state: `revoked_clients: {listed, known, error}`.
Reading it needs `get` on that one ConfigMap for the engine's identity. The
scoped `Role` and `RoleBinding` in `deploy/crds.yaml` bind both the
`storm-block/stormblock` and `kube-system/stormblock` ServiceAccounts; stormcos
must deploy that manifest for the grant to take effect. stormcentral needs
`create`, `get`, `update` and `patch` on the ConfigMap for first revocation and
later changes (stormcos RBAC). An HTTP 403 is an unreadable list and keeps
named clients refused; a readable 404 is an empty list.

### Named forge client certificates (#772)

stormcentral issues a tool on forge (the owner's drive tool, ktest, later the
installer) a client certificate from the node CA, its key kept by the tool
(stormcentral#1996): `CN=forge-client:<name>`, one O per scope granted,
`stormcentral:forge-client:read`, `…:map`, `…:seal`, no SAN, at most 720 h
(stormcert's policy, stormcos#1709). stormcentral's own
`CN=stormcentral, O=stormcentral:forge` is not one, and is unchanged.

- **Which:** a node-CA certificate whose CN starts `forge-client:`, or that
  carries any O starting `stormcentral:forge-client:` (stormcentral#1996's
  first spelling, `CN=sc-cred-*` / `O=stormcentral:credential`, too). It is
  **never** the node token's tier, whatever else it carries.
- **Every request** is put to the one scope it needs
  (`mgmt::forge_clients::scope`):

  | scope | reaches |
  |---|---|
  | `read` | `GET`/`HEAD` `/api/v1/volumes`, `/api/v1/volumes/{id}` and its `health`, `lineage`, `legs`, `attach`, `digest` (#816); `/api/v1/exports`, `/api/v1/exports/{id}` |
  | `map` | `POST /api/v1/volumes` (create), `POST …/{id}/clone`, `POST`/`DELETE …/{id}/attach`, `POST /api/v1/exports`, `DELETE /api/v1/exports/{id}` |
  | `seal` | `POST /api/v1/volumes/{id}/seal`, `PUT /api/v1/volumes/{id}/provenance` (#816) |

  Anything else (any other route, `/v1`, `/serve/v1`, the kube surface, a
  volume's delete or unseal, `/api/v1/forge-clients` itself) is **403**,
  before any review. The public probes stay open.
- **The review:** a SubjectAccessReview to `[management.kubernetes]`'s
  apiserver for the user (the CN), the groups (every O, plus
  `system:authenticated`), verb = the scope, `storage.storm.io` resource
  `forge-clients`, no name, no namespace; cached a minute as other reviews
  are. stormcos binds `stormcentral:forge-client:<scope>` to just that verb
  (`stormcos:forge-client-<scope>`), so a certificate reaches what its O
  values say and RBAC can take a scope away. Denied → 403 with the reason;
  the apiserver unreachable → 503; no apiserver named → 403.
  `admin_gate = audit` loosens none of it.
- **Revoked:** `tls_client_crl` names the node CA's CRL (PEM or DER;
  `/etc/stormcert/crl/root.crl` on stormcos), re-read when it changes. A
  named client's certificate it lists, or whose status it cannot give, is no
  credential: **401** (`… is revoked by the node CA's CRL`), from its next
  connection: a changed CRL ends open ones after their request in flight, as
  forge's does. Unset, or set and not there yet: **no** named client is a
  credential (it could not be revoked). Any other node-CA certificate the CRL
  lists is no credential either (stormcos's engine-TLS test revokes one); one
  whose status it cannot give (another CA's of the bundle) is let be, and
  with no CRL they are not checked, as before.
- **Expired:** refused at the handshake, as any certificate is: no HTTP
  answer.
- **Seen:** every request is in the record by serial
  (`<data_dir>/forge-clients.json`, 0600, written at a first sight, a
  refusal, and at most a minute after a use): `GET /api/v1/forge-clients`
  (an ordinary read: the node token, stormcentral's certificate, a reviewed
  `list forge-clients`) answers `{items: [{name, serial, fingerprint, scopes,
  not_after, expired, first_seen_at, last_used_at, last_allowed_at,
  last_refused_at, last_request, last_decision, uses, refused,
  revoked_seen_at}]}`; `GET /api/v1/forge-clients/{name}` one name's serials
  (a renewal is a new serial). No certificate material. The audit log names
  it `forge-client:<name>:sha256:<16 hex>`, for every refusal and every call
  that is not a read; the volumes it makes are recorded as its (#422).

**Renewal.** stormcert renews the pair. The listener looks at the pair's and
the CA's modification times at most every 5 s, as connections arrive. A set
that loads is used from the next connection on, with no restart. A set that
does not load (a renewal half-written) is logged and the previous one is kept.

**A configured file that is not there yet (#483).** On a stormcos node the
engine serves the volumes stormcert runs from, so the pair, the node CA,
forge's CA and forge's CRL all appear after it starts. None of them stops the
engine, and each is taken up when it appears, with no restart (the files are
looked at every 5 s, connection or not):

| missing | meanwhile |
|---|---|
| `tls_cert` or `tls_key` | **plain HTTP**, as with no TLS configured, tokens in the clear with it. When both are there new connections are HTTPS and plain ones end after their request in flight. Once a pair has been served, this process never goes back to plain: if the files go, it keeps the pair it holds. A restart with the pair gone serves plain again, and says so |
| `tls_client_ca` | no client certificate is a credential at the node token's tier |
| `tls_client_crl` | no named forge client certificate is a credential; the node CA's others are not checked for revocation |
| `tls_admin_ca` | no certificate is admin, nor a forge node |
| `tls_admin_crl` (with the key set) | **fails closed**: whether a certificate from forge's CA is revoked cannot be told, so none is admin or a forge node. Unlike the key unset, where revocation is not checked and the start says so |

**While callers move: `tls_mode` (#525, stormcos#374).** `required`, the
default, is what is described here: with a pair, the port is TLS and a plain
connection fails its handshake. `optional` takes both on one port for as long
as a release train moves its callers one golden at a time: a connection whose
first byte is 0x16 is a TLS handshake, any other is served plain (one that says
nothing for 30 s is closed). A plain connection carries no certificate, so only
a token is a credential on it, and **that token crosses in the clear**, as it
does from such a caller today. Nothing else changes: the same routes, the same
checks, on both.

The exit test is `stormblock_mgmt_plain_requests_total{caller,route}` on
`/metrics`: every request served in plain on a listener with TLS configured, in
either mode, by caller address and route family (`GET /api/v1/volumes/…`, never
an id, a name or a ticket). A new caller + route also writes one `audit.log`
line (`verb: plain-request`) and a WARN. A made-up path cannot grow it past 1024
pairs: the rest count as `other`. When a release shows it no longer moving past
boot, set `required` and remove the key. Health says `tls.mode`.

While `optional`, the URLs this engine hands out (the finder's answer, a
golden's ticket) stay `http`, whatever is served: they must work for a caller
who has not moved. They become `https` with `required`, so whoever follows one
needs the CA by then, and the count cannot show that in advance: it shows only
that they are still plain.

A certificate is judged at its handshake, so when a CA or CRL changes (appears,
is replaced or goes) open connections end after their request in flight and the
caller's next one is judged afresh: a caller connected before the CA appeared
was asked for no certificate, and one forge has just revoked keeps nothing. A
renewed pair alone ends nothing.

The start logs each one. `GET /api/v1/health` has `tls: {serving: "https"|"http",
missing: ["tls_admin_crl", …], names, uncovered}` (key names only; left out
with no TLS configured; `names` and `uncovered` below, #662). The scheme a golden's ticket URL and the appliance finder hand out
follows what is served. `[fabric]`'s certificate and CA, which default to these
files, are the same: until they are there a peer sees no credential and cannot
be verified.

A file that **is** there and does not parse is still an error at start: no API
is served, and the engine logs it. After start it is a renewal half-written, as
above. Plain and TLS at once on :9090 while callers move is #525.

**The names the pair is valid for (#662).** The engine serves the pair it is
given and mints nothing: which names and addresses the certificate carries is
stormcert's (`stormcert-agent serving --node-names`, stormcert#173: the
hostname, its FQDN and every global address, found again at each renewal and
re-issued when one appears) and the unit's flags are stormcos's
(`stormcert-serving-stormblock`, stormcos#1553). A node with two leases and a
pair naming one refuses every caller on the other at its name check (server8,
forge1's appliance upgrades 12.94 and 12.95). So the engine says it: health's
`tls.names` is the served certificate's SANs (`{dns: [...], ip: [...]}`) and
`tls.uncovered` the node's own addresses it does not name, left out when there
are none. An address counts as stormcert counts it: global unicast, not
loopback, link-local or IPv4-mapped, not on `lo`, `cilium*`, `lxc*`, `veth*`,
`flowsdn*`, `kube-ipvs*`, `docker*`, `cni*` or `flannel*`. The addresses are
looked at with the files (every few seconds, on a connection); a change of the
uncovered set is logged at WARN (`management TLS: the served certificate does
not name …`), and a pair that names them all at INFO.

**The boot port (#524).** Pre-boot firmware cannot do TLS, so
`[management] boot_listen` (9089 by convention; unset, no such listener) serves
what a machine asks before it has a system, in plain and with no credential:

| verb | who |
|---|---|
| `GET /api/v1/health` | stormbootx, the initramfs |
| `GET /api/v1/synonyms/boothost/<name>/intent` | stormbootx |
| `POST /api/v1/synonyms/boothost/<name>/claim`, `…/default/claim` | stormbootx, the initramfs (`boot-claim`) |
| `GET …/boothost/<name>/command`, `POST …/command/done` | stormbootx (#494) |
| `POST …/boothost/<name>/installed` | the install report |

Anything else there is 404, before any credential is looked at; these verbs'
own rules are the ones `:9090` has. Health says `boot_listen {addr, listening}`:
a port something else holds is tried again every 5 s, and the API goes on.

**On this port, what a claim answers crosses the wire in the clear**, as it does
on a plain `:9090` today: the machine's install-config (with whatever it holds,
stormupdate's token among it), forge's CA and bootstrap token, and the host
secret. Anyone on the segment can read them, and, since a claim takes no
credential, can ask for them. A firmware with no TLS has nothing to protect
them with; keep the boot network to the machines it boots.

The host secret is used on the management API, not here, so a claim's reply names
that: `management_url`, the advertised host (else the one the claim reached),
the API's port, and its scheme (`http` while `tls_mode = "optional"`). `boot-claim`
keeps it as `appliance` in the host secret's file. A node's copy is as of its
last claim. The install ticket keeps the boot port: `installed` is on the list.

Not done here: callers switching to `https://` with the node CA and a
client pair is theirs, and the pair and settings in the node's config are
stormcos's (stormcos#81).

## Where it lives in the code

* `src/mgmt/auth.rs` — resolution (config → environment → token file → mint),
  the middleware the whole router is wrapped in, and the boot line.
* `src/mgmt/tls.rs` — the TLS pair, the node CA a client certificate is
  verified against, and the reload when they are renewed (#203).
* `src/mgmt/forge_clients.rs` — a named forge client's scopes, its review
  and the last-used record (#772).
* `src/serve/api.rs` — `decide`, `is_public`, `is_destructive`: the check
  itself, in one place, so `/api/v1`, `/v1`, `/serve/v1` and the kube surface
  cannot answer differently.

The check was written long before #107 and guarded `/v1` alone. That is the
shape of hole worth remembering: the mechanism existed, the setting existed,
and nothing connected them — so a node whose config named a token read as
closed and answered `POST /api/v1/fstemplates` from anywhere.
