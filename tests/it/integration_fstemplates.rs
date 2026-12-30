//! `/api/v1/fstemplates` over HTTP — the surface consumers actually call (#38).
//!
//! The unit tests in `src/fs/` cover the on-disk format and the lifecycle;
//! these cover the contract a CSI driver, mkube or stormblock-registry sees:
//! status codes, idempotency guards, and the promise that every clone comes
//! out with its own filesystem identity.

use crate::common;
use std::sync::Arc;

use stormblock::drive::BlockDevice;
use stormblock::fs::ext4;
use stormblock::mgmt::config::StormBlockConfig;
use stormblock::mgmt::AppState;
use stormblock::volume::{VolumeId, VolumeManager, DEFAULT_EXTENT_SIZE};

use tempfile::TempDir;
use tokio::net::TcpListener;
use uuid::Uuid;

async fn start(state: Arc<AppState>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let router = stormblock::mgmt::api::router(state.clone());
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    common::wait_for_listener(addr).await;
    (base_url, handle)
}

/// A node with one slab and a data dir, which is all templates need — no RAID
/// array, no export: a template clone is placed by the slab registry.
async fn setup(dir: &TempDir) -> Arc<AppState> {
    setup_with(dir, |_| {}).await
}

/// [`setup`] with the config changed first (#649: `[owners]`).
async fn setup_with(dir: &TempDir, tune: impl FnOnce(&mut StormBlockConfig)) -> Arc<AppState> {
    let devices = common::create_file_devices(dir, 1, 2 * 1024 * 1024 * 1024).await;
    let mut vm = VolumeManager::new(DEFAULT_EXTENT_SIZE);
    vm.add_backing_device(stormblock::raid::RaidArrayId(Uuid::new_v4()), devices[0].clone())
        .await;

    let mut config = StormBlockConfig::default();
    config.management.data_dir = Some(dir.path().to_str().unwrap().to_string());
    // Pinned off so the attach assertions below are the same on every machine.
    // The default is on, and a build host that happens to have `ublk_drv`
    // loaded would otherwise get a local device where a build host without it
    // gets nvme-tcp — a test whose answer depends on the kernel it ran on.
    config.management.ublk_transport = false;
    tune(&mut config);
    let slab_registry = vm.registry().clone();
    let gem = vm.gem().clone();
    Arc::new(AppState::new(config, vm, slab_registry, gem))
}

/// The filesystem UUID a volume actually carries, read off its superblock.
async fn fs_uuid_on_disk(state: &AppState, volume_id: Uuid) -> Uuid {
    let dev: Arc<dyn BlockDevice> = {
        let vm = state.volume_manager.lock().await;
        vm.get_volume(&VolumeId(volume_id)).expect("volume exists")
    };
    let layout = ext4::read_layout(&dev).await.unwrap();
    assert!(layout.clean, "a clone must be mountable read-write as handed out");
    // Handed out is handed out: it has to pass a real check, not merely parse.
    let report = ext4::check(&dev).await.unwrap();
    assert!(report.is_clean(), "clone fails fsck: {:?}", report.problems);
    layout.uuid
}

#[tokio::test]
async fn create_seals_in_one_call_and_lists() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({
            "name": "ext4-64m",
            "size": "64M",
            "label": "storm",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let body: serde_json::Value = resp.json().await.unwrap();
    let t = &body["template"];
    assert_eq!(t["state"], "ready", "formatting happens here, so no second call");
    assert_eq!(t["fs"], "ext4");
    // The default is what `mke2fs -t ext4` writes: journal, checksums, and the
    // seed that keeps a clone's UUID stamp a single write.
    assert_eq!(t["journal"], true);
    assert_eq!(t["metadata_csum"], true);
    assert_eq!(t["metadata_csum_seed"], true);
    assert!(t["sealed_volume_id"].is_string());
    assert!(t["fs_uuid"].is_string());

    // Fetchable by name as well as by id — consumers know the name.
    let by_name: serde_json::Value = client
        .get(format!("{url}/api/v1/fstemplates/ext4-64m"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(by_name["id"], t["id"]);

    let list: serde_json::Value = client
        .get(format!("{url}/api/v1/fstemplates"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["count"], 1);

    // The list's ETag (#776): sent back, a 304 with no body while nothing
    // changed; a stale one, the list again.
    let r = client.get(format!("{url}/api/v1/fstemplates")).send().await.unwrap();
    let etag = r.headers().get("etag").expect("an ETag").to_str().unwrap().to_string();
    let r = client.get(format!("{url}/api/v1/fstemplates")).header("if-none-match", &etag).send().await.unwrap();
    assert_eq!(r.status(), 304);
    assert!(r.bytes().await.unwrap().is_empty());
    let r = client.get(format!("{url}/api/v1/fstemplates")).header("if-none-match", "\"stale\"").send().await.unwrap();
    assert_eq!(r.status(), 200);

    // A duplicate name is a conflict, not a second template.
    let dup = client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "ext4-64m", "size": "64M" }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), 409);

    server.abort();
}

#[tokio::test]
async fn every_clone_gets_its_own_filesystem_uuid() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    let created: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "golden", "size": "64M", "label": "storm" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let template_uuid: Uuid = created["template"]["fs_uuid"].as_str().unwrap().parse().unwrap();

    // Two clones, one through each door: the template's clone endpoint and
    // from_template on the volume API.
    let a: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates/golden/clone"))
        .json(&serde_json::json!({ "name": "pvc-a" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let b_resp = client
        .post(format!("{url}/api/v1/volumes"))
        .json(&serde_json::json!({ "name": "pvc-b", "from_template": "golden" }))
        .send()
        .await
        .unwrap();
    assert_eq!(b_resp.status(), 201);
    let b: serde_json::Value = b_resp.json().await.unwrap();

    let a_id: Uuid = a["volume_id"].as_str().unwrap().parse().unwrap();
    let b_id: Uuid = b["id"].as_str().unwrap().parse().unwrap();

    let a_uuid = fs_uuid_on_disk(&state, a_id).await;
    let b_uuid = fs_uuid_on_disk(&state, b_id).await;
    assert_ne!(a_uuid, b_uuid, "two clones must not share an identity");
    assert_ne!(a_uuid, template_uuid);
    assert_ne!(b_uuid, template_uuid);
    // The reported UUID is the one on disk, not a hopeful guess.
    assert_eq!(a["fs_uuid"].as_str().unwrap().parse::<Uuid>().unwrap(), a_uuid);
    assert_eq!(b["fs_uuid"].as_str().unwrap().parse::<Uuid>().unwrap(), b_uuid);

    // The template itself keeps its own.
    let sealed: Uuid = created["template"]["sealed_volume_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(fs_uuid_on_disk(&state, sealed).await, template_uuid);

    let count = client
        .get(format!("{url}/api/v1/fstemplates/golden"))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap()["clones"]
        .as_u64()
        .unwrap();
    assert_eq!(count, 2);

    server.abort();
}

#[tokio::test]
async fn clone_grows_but_never_shrinks() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "t", "size": "64M" }))
        .send()
        .await
        .unwrap();

    let big: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates/t/clone"))
        .json(&serde_json::json!({ "name": "big", "size": "128M" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(big["size_bytes"], 128 * 1024 * 1024);

    // Asking for less than the template leaves the volume alone — shrinking
    // would cut into a filesystem that does not know about it.
    let small: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates/t/clone"))
        .json(&serde_json::json!({ "name": "small", "size": "16M" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(small["size_bytes"], 64 * 1024 * 1024);

    server.abort();
}

#[tokio::test]
async fn journal_variants_coexist() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    for (name, journal) in [("ext4-nojournal-256m", false), ("ext4-journal-256m", true)] {
        let body: serde_json::Value = client
            .post(format!("{url}/api/v1/fstemplates"))
            .json(&serde_json::json!({ "name": name, "size": "256M", "journal": journal }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["template"]["journal"], journal, "{name}");

        let sealed: Uuid = body["template"]["sealed_volume_id"].as_str().unwrap().parse().unwrap();
        let dev: Arc<dyn BlockDevice> = {
            let vm = state.volume_manager.lock().await;
            vm.get_volume(&VolumeId(sealed)).unwrap()
        };
        let l = ext4::read_layout(&dev).await.unwrap();
        assert_eq!(l.has_journal, journal, "{name} on disk");
        assert!(!l.needs_recovery, "{name} must not ship with a replay pending");
    }

    server.abort();
}

/// Features are chosen per template in `mke2fs -O` terms. The default is what
/// `mke2fs -t ext4` writes, which is also what RouterOS's own format-drive
/// produces; a consumer that predates any of it turns that bit off by name.
#[tokio::test]
async fn features_are_a_per_template_choice() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    for (name, wide) in [("ext4-narrow-256m", false), ("ext4-256m", true)] {
        let features = if wide { None } else { Some("^64bit,^metadata_csum") };
        let body: serde_json::Value = client
            .post(format!("{url}/api/v1/fstemplates"))
            .json(&serde_json::json!({ "name": name, "size": "256M", "features": features }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["template"]["64bit"], wide, "{name}");
        assert_eq!(body["template"]["metadata_csum"], wide, "{name}");

        let sealed: Uuid = body["template"]["sealed_volume_id"].as_str().unwrap().parse().unwrap();
        let dev: Arc<dyn BlockDevice> = {
            let vm = state.volume_manager.lock().await;
            vm.get_volume(&VolumeId(sealed)).unwrap()
        };
        let l = ext4::read_layout(&dev).await.unwrap();
        assert_eq!(l.sixty_four_bit, wide, "{name} on disk");
        assert!(l.clean);
        assert!(ext4::check(&dev).await.unwrap().is_clean(), "{name} fails fsck");
    }

    // A clone of the default template keeps the features and still gets its
    // own identity: metadata_csum is on, and the seed that comes with it is
    // what keeps the stamp a single superblock write.
    let clone: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates/ext4-256m/clone"))
        .json(&serde_json::json!({ "name": "wide-clone" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id: Uuid = clone["volume_id"].as_str().unwrap().parse().unwrap();
    let dev: Arc<dyn BlockDevice> = {
        let vm = state.volume_manager.lock().await;
        vm.get_volume(&VolumeId(id)).unwrap()
    };
    let l = ext4::read_layout(&dev).await.unwrap();
    assert!(l.sixty_four_bit && l.metadata_csum && l.csum_seed);
    assert!(l.clean);
    assert_eq!(clone["fs_uuid"].as_str().unwrap().parse::<Uuid>().unwrap(), l.uuid);
    let report = ext4::check(&dev).await.unwrap();
    assert!(report.is_clean(), "stamping invalidated checksums: {:?}", report.problems);

    server.abort();
}

#[tokio::test]
async fn unsealed_templates_cannot_be_cloned_and_seal_verifies() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    // The two-phase form: a raw volume for an initiator to format.
    let created: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "external", "size": "64M", "format": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["template"]["state"], "awaiting_format");
    let id = created["template"]["id"].as_str().unwrap().to_string();
    let raw: Uuid = created["template"]["raw_volume_id"].as_str().unwrap().parse().unwrap();

    let refused = client
        .post(format!("{url}/api/v1/fstemplates/external/clone"))
        .json(&serde_json::json!({ "name": "too-early" }))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 409, "an unsealed template is not cloneable");

    // Nothing has formatted it, so sealing must refuse rather than snapshot
    // whatever happens to be there.
    let unformatted = client
        .post(format!("{url}/api/v1/fstemplates/{id}/seal"))
        .send()
        .await
        .unwrap();
    assert_eq!(unformatted.status(), 409);

    // Format it the way an initiator would, then dirty the superblock the way
    // an unclean unmount does (stormblock-registry#10). No metadata_csum here,
    // so patching the flags by hand leaves a superblock that still parses —
    // the state flags are what is under test, not checksum handling.
    {
        let dev: Arc<dyn BlockDevice> = {
            let vm = state.volume_manager.lock().await;
            vm.get_volume(&VolumeId(raw)).unwrap()
        };
        ext4::format(
            &dev,
            &ext4::Ext4Params {
                features: Some("^metadata_csum".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // s_state at 0x3A and s_feature_incompat at 0x60, both relative to the
        // superblock's home 1024 bytes in.
        let mut block = vec![0u8; 4096];
        dev.read(0, &mut block).await.unwrap();
        let sb = 1024usize;
        block[sb + 0x3A..sb + 0x3C].copy_from_slice(&0x0003u16.to_le_bytes()); // VALID_FS|ERROR_FS
        let incompat = u32::from_le_bytes(block[sb + 0x60..sb + 0x64].try_into().unwrap());
        block[sb + 0x60..sb + 0x64].copy_from_slice(&(incompat | 0x0004).to_le_bytes()); // RECOVER
        let mut done = 0;
        while done < block.len() {
            done += dev.write(done as u64, &block[done..]).await.unwrap();
        }
        dev.flush().await.unwrap();
    }

    let dirty = client
        .post(format!("{url}/api/v1/fstemplates/{id}/seal"))
        .send()
        .await
        .unwrap();
    assert_eq!(dirty.status(), 409, "VALID_FS alone is not enough to seal");
    let why: serde_json::Value = dirty.json().await.unwrap();
    let msg = why["error"].as_str().unwrap();
    assert!(msg.contains("ERROR_FS"), "{msg}");
    assert!(msg.contains("RECOVER"), "{msg}");

    // force is the operator's escape hatch.
    let forced = client
        .post(format!("{url}/api/v1/fstemplates/{id}/seal?force=true"))
        .send()
        .await
        .unwrap();
    assert_eq!(forced.status(), 200);
    assert_eq!(forced.json::<serde_json::Value>().await.unwrap()["state"], "ready");

    server.abort();
}

/// Deleting a template takes its volume with it, and leaves its clones alone
/// (#47). `?purge=false` is the way to keep the volume — and what a node that
/// does keep one ends up with is exactly what the orphan endpoint reports.
#[tokio::test]
async fn delete_purges_its_volume_and_spares_the_clones() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    let created: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "t", "size": "64M" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["template"]["id"].as_str().unwrap().to_string();
    // Sealed: the scratch volume is gone, and only the snapshot remains.
    assert!(created["template"]["raw_volume_id"].is_null());

    let clone: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates/t/clone"))
        .json(&serde_json::json!({ "name": "c" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let clone_id = clone["volume_id"].as_str().unwrap().to_string();

    // A descendant no longer blocks the purge: the clone holds its own
    // refcounted reference to every extent it inherited.
    let purged = client
        .delete(format!("{url}/api/v1/fstemplates/{id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(purged.status(), 200);
    let body: serde_json::Value = purged.json().await.unwrap();
    assert_eq!(body["purged_volumes"].as_array().unwrap().len(), 1);

    assert_eq!(
        client.get(format!("{url}/api/v1/fstemplates/{id}")).send().await.unwrap().status(),
        404
    );
    assert_eq!(
        client.get(format!("{url}/api/v1/volumes/{clone_id}")).send().await.unwrap().status(),
        200,
        "the clone outlives the template it came from"
    );

    server.abort();
}

/// The state #47 found a node in, and the way out of it.
#[tokio::test]
async fn kept_volumes_show_up_as_orphans_and_are_reclaimable() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    let created: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "t", "size": "64M" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["template"]["id"].as_str().unwrap().to_string();
    let sealed = created["template"]["sealed_volume_id"].as_str().unwrap().to_string();
    client
        .post(format!("{url}/api/v1/fstemplates/t/clone"))
        .json(&serde_json::json!({ "name": "pvc-1" }))
        .send()
        .await
        .unwrap();

    // A live template is not debris.
    let clean: serde_json::Value = client
        .get(format!("{url}/api/v1/fstemplates/orphans"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clean["count"], 0);
    let manager = state.volume_manager.lock().await;
    let response = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        client.get(format!("{url}/api/v1/fstemplates/orphans")).send(),
    ).await.expect("orphan listing waited for the volume manager").unwrap();
    assert_eq!(response.status(), 200);
    drop(manager);

    // The old behaviour, asked for explicitly: forget the template, keep its
    // volume. Nothing afterwards can name that volume from the store.
    let kept = client
        .delete(format!("{url}/api/v1/fstemplates/{id}?purge=false"))
        .send()
        .await
        .unwrap();
    assert_eq!(kept.status(), 200);
    assert_eq!(kept.json::<serde_json::Value>().await.unwrap()["purged_volumes"][0], serde_json::Value::Null);

    let found: serde_json::Value = client
        .get(format!("{url}/api/v1/fstemplates/orphans"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(found["count"], 1);
    assert_eq!(found["orphans"][0]["volume_id"], sealed);

    let reclaimed: serde_json::Value = client
        .delete(format!("{url}/api/v1/fstemplates/orphans"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reclaimed["count"], 1);
    assert_eq!(
        client.get(format!("{url}/api/v1/volumes/{sealed}")).send().await.unwrap().status(),
        404
    );

    // And the consumer's clone was never in the set.
    let volumes: serde_json::Value = client
        .get(format!("{url}/api/v1/volumes"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = volumes["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"pvc-1"), "{names:?}");

    server.abort();
}

#[tokio::test]
async fn unknown_template_and_bad_input_are_reported_precisely() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    assert_eq!(
        client.get(format!("{url}/api/v1/fstemplates/nope")).send().await.unwrap().status(),
        404
    );
    assert_eq!(
        client
            .post(format!("{url}/api/v1/volumes"))
            .json(&serde_json::json!({ "name": "x", "from_template": "nope" }))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    // No size at all.
    assert_eq!(
        client
            .post(format!("{url}/api/v1/fstemplates"))
            .json(&serde_json::json!({ "name": "x" }))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    // A filesystem this engine does not write.
    assert_eq!(
        client
            .post(format!("{url}/api/v1/fstemplates"))
            .json(&serde_json::json!({ "name": "x", "size": "64M", "fs": "xfs" }))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    // A plain volume needs somewhere to be placed, and this node has slabs —
    // so it is created. It used to need an `array_id`, which slab placement
    // made obsolete: a volume's extents pick their own slabs, and demanding
    // an array binding refused the one request every consumer sends.
    assert_eq!(
        client
            .post(format!("{url}/api/v1/volumes"))
            .json(&serde_json::json!({ "name": "x", "size": "64M" }))
            .send()
            .await
            .unwrap()
            .status(),
        201
    );

    server.abort();
}

/// Physical slots in use across every slab — what a clone actually costs the
/// pool, as opposed to the shared extents it maps.
async fn slots_in_use(state: &AppState) -> u64 {
    let reg = state.slab_registry.read().await;
    reg.iter().map(|(_, slab)| slab.allocated_slots()).sum()
}

/// A template is cheap to keep, and a clone costs almost nothing on top: the
/// clone shares every extent and copies only the one the UUID stamp lands in.
/// That ratio is the whole point of the feature.
#[tokio::test]
async fn a_clone_costs_one_extent_not_a_filesystem() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    let before_template = slots_in_use(&state).await;
    client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "t", "size": "512M" }))
        .send()
        .await
        .unwrap();
    let template_cost = slots_in_use(&state).await - before_template;
    // A 512 MiB ext4 describes ~8 MiB of inode tables alone; writing it as a
    // template must not materialise them.
    assert!(
        template_cost * DEFAULT_EXTENT_SIZE < 64 * 1024 * 1024,
        "the template took {template_cost} slots"
    );

    let before_clone = slots_in_use(&state).await;
    let clone: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes"))
        .json(&serde_json::json!({ "name": "c", "from_template": "t" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let clone_cost = slots_in_use(&state).await - before_clone;
    assert_eq!(clone_cost, 1, "a clone should copy exactly the stamped extent");
    // It still presents the whole filesystem, shared. `allocated_bytes` is
    // what the clone costs (5e4e5d3) and `shared_bytes` what it maps through
    // its template, so the sharing shows in the second.
    assert_eq!(clone["virtual_size_bytes"], 512 * 1024 * 1024);
    assert_eq!(clone["allocated_bytes"].as_u64().unwrap(), clone_cost * DEFAULT_EXTENT_SIZE);
    assert!(clone["shared_bytes"].as_u64().unwrap() > 0, "the clone maps its template's extents");

    server.abort();
}

/// The engine can check and repair a filesystem on a volume nobody has
/// mounted — which is the only way a RouterOS volume gets fscked at all, since
/// RouterOS has neither an fsck nor a clean unmount for a network disk.
#[tokio::test]
async fn volumes_can_be_checked_and_repaired_in_place() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    let created: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "t", "size": "64M" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tid = created["template"]["sealed_volume_id"].as_str().unwrap().to_string();
    let clone: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates/t/clone"))
        .json(&serde_json::json!({ "name": "c" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clone["verified"], true, "clones are checked before hand-off");
    let vol = clone["volume_id"].as_str().unwrap();

    let report: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes/{vol}/fsck"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(report["clean"], true, "{report}");
    assert_eq!(report["exit_code"], 0);
    assert!(report["problems"].as_array().unwrap().is_empty());
    assert!(report["directories"].as_u64().unwrap() >= 1, "root at least");

    // #496: an unsealed volume is checked as its next mount would find it, on
    // a snapshot of one moment, and the snapshot is gone afterwards; the
    // volume's own bytes are not touched. `?live=true` reads it as it is.
    assert_eq!(report["view"], "snapshot", "{report}");
    assert!(report["replayed"].is_object(), "{report}");
    let dev = state
        .volume_manager
        .lock()
        .await
        .get_volume(&VolumeId(vol.parse().unwrap()))
        .unwrap();
    let mut before = vec![0u8; 64 << 20];
    dev.read(0, &mut before).await.unwrap();
    for _ in 0..3 {
        let r: serde_json::Value = client
            .post(format!("{url}/api/v1/volumes/{vol}/fsck"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!((r["view"].as_str(), r["clean"].as_bool()), (Some("snapshot"), Some(true)), "{r}");
    }
    let mut after = vec![0u8; 64 << 20];
    dev.read(0, &mut after).await.unwrap();
    assert!(before == after, "the check wrote to the volume it checked");
    let listed: serde_json::Value = client
        .get(format!("{url}/api/v1/volumes?kind=all"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!listed.to_string().contains("fsck-snapshot-"), "a check's snapshot was left: {listed}");
    let live: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes/{vol}/fsck?live=true"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!((live["view"].as_str(), live["clean"].as_bool()), (Some("live"), Some(true)), "{live}");
    // A sealed volume cannot change: read as it is.
    let sealed: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes/{tid}/fsck"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sealed["view"], "sealed", "{sealed}");

    // A volume that does not exist is a 404, not a crash.
    let missing = client
        .post(format!("{url}/api/v1/volumes/{}/fsck", Uuid::new_v4()))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    server.abort();
}

/// A template can ship content, and every clone inherits it without the file
/// ever being written again. This is the piece that needs no mount, no loop
/// device and no attach — the engine writes into its own volume.
#[tokio::test]
async fn templates_can_carry_files_that_clones_inherit() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    let created = client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({
            "name": "seeded",
            "size": "64M",
            "files": [
                { "path": "/etc/hostname", "contents": "router\n" },
                { "path": "/etc/conf.d/net", "contents": "dhcp\n" },
                { "path": "/boot.bin", "contents_base64": "AAECAw==" },
            ],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let body: serde_json::Value = created.json().await.unwrap();
    assert_eq!(body["template"]["state"], "ready", "{body}");
    let seeded = body["template"]["seeded"].as_array().unwrap();
    assert_eq!(seeded.len(), 3);

    // The clone carries the content, and is still a filesystem that checks out.
    let clone: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates/seeded/clone"))
        .json(&serde_json::json!({ "name": "pvc" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clone["verified"], true);
    let vol = clone["volume_id"].as_str().unwrap();

    let file: serde_json::Value = client
        .get(format!("{url}/api/v1/volumes/{vol}/files?path=/etc/hostname"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    use base64::Engine;
    let got = base64::engine::general_purpose::STANDARD
        .decode(file["contents_base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(got, b"router\n", "clone did not inherit the seeded file");

    // A binary file survives the round trip byte for byte.
    let bin: serde_json::Value = client
        .get(format!("{url}/api/v1/volumes/{vol}/files?path=/boot.bin"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bin["contents_base64"], "AAECAw==");

    // A directory reads as a listing.
    let etc: serde_json::Value = client
        .get(format!("{url}/api/v1/volumes/{vol}/files?path=/etc"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = etc["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"hostname"), "{names:?}");
    assert!(names.contains(&"conf.d"), "{names:?}");

    // Writing into a clone afterwards leaves it checkable, and does not reach
    // back into the template it came from.
    let wrote: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes/{vol}/files"))
        .json(&serde_json::json!({
            "files": [{ "path": "/etc/hostname", "contents": "pvc-1\n" }],
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(wrote["clean"], true, "{wrote}");

    let sealed: Uuid = body["template"]["sealed_volume_id"].as_str().unwrap().parse().unwrap();
    let template_file: serde_json::Value = client
        .get(format!("{url}/api/v1/volumes/{sealed}/files?path=/etc/hostname"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let template_got = base64::engine::general_purpose::STANDARD
        .decode(template_file["contents_base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(template_got, b"router\n", "the clone wrote through to its template");

    server.abort();
}

// ---------------------------------------------------------------- standing by

use stormblock::fs::template::{self, ClaimSpec, TemplateSpec};

/// vm + store handles, which is what the template layer takes.
async fn parts(dir: &TempDir) -> Arc<AppState> {
    setup(dir).await
}

/// `create` formats and seals in one call, so this is already Ready.
async fn sealed_template(state: &AppState, name: &str) -> Uuid {
    let spec = TemplateSpec::new(name, 64 * 1024 * 1024);
    let t = template::create(&state.volume_manager, &state.fstemplates, &spec)
        .await
        .expect("create");
    assert_eq!(t.state, stormblock::fs::TemplateState::Ready);
    t.id
}

/// A claim mints its clone now, and nothing is left standing by (#137).
///
/// #55 kept a pre-minted clone per template because a mint was believed to
/// cost seconds. It is a snapshot, one superblock write and one metadata
/// persist, so there is nothing to mint ahead — and no volume on the node
/// that nobody asked for.
#[tokio::test]
async fn a_claim_mints_now_and_leaves_nothing_standing() {
    let dir = TempDir::new().unwrap();
    let state = parts(&dir).await;
    let id = sealed_template(&state, "pvc-64m").await;
    let before = state.volume_manager.lock().await.list_volumes().await.len();

    let a = template::claim(&state.volume_manager, &state.fstemplates, &id.to_string(), &ClaimSpec::default())
        .await
        .unwrap();
    let b = template::claim(&state.volume_manager, &state.fstemplates, &id.to_string(), &ClaimSpec::default())
        .await
        .unwrap();
    assert_ne!(a.volume_id, b.volume_id, "every claim is its own clone");
    assert_ne!(a.fs_uuid, b.fs_uuid, "and its own filesystem identity");
    assert!(a.verified && b.verified, "the stamp was read back");

    // Two claims, two volumes — and nothing else appeared, now or later.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let vm = state.volume_manager.lock().await;
    let names: Vec<String> = vm.list_volumes().await.into_iter().map(|(_, n, ..)| n).collect();
    assert_eq!(names.len(), before + 2, "{names:?}");
    assert!(names.iter().all(|n| !n.starts_with("standby-")), "{names:?}");
    assert_eq!(names.iter().filter(|n| n.starts_with("claim-pvc-64m-")).count(), 2, "{names:?}");
    drop(vm);
    assert_eq!(state.fstemplates.lock().await.get(&id).unwrap().clones, 2);
}

/// A clone of a sealed blank is not fsck'd one by one (#137): the blank was
/// checked when it was sealed and cannot change, and the one write a mint
/// makes — the superblock — is read back. What that hands out is still a
/// clean filesystem with its own identity, which a full check confirms here.
#[tokio::test]
async fn a_clone_of_a_sealed_blank_needs_no_fsck_of_its_own() {
    let dir = TempDir::new().unwrap();
    let state = parts(&dir).await;
    let id = sealed_template(&state, "blank-verify").await;
    let spec = stormblock::fs::CloneSpec::new("pvc-x");
    assert!(spec.verify, "asking to verify is still the default");
    let c = template::clone_template(&state.volume_manager, &state.fstemplates, &id.to_string(), &spec)
        .await
        .unwrap();
    assert!(c.verified);

    let dev = state.volume_manager.lock().await.get_volume(&c.volume_id).unwrap();
    let layout = ext4::read_layout(&dev).await.unwrap();
    assert_eq!(Some(layout.uuid), c.fs_uuid, "the identity the clone reports is on disk");
    let t = state.fstemplates.lock().await.get(&id).unwrap().clone();
    assert_ne!(Some(layout.uuid), t.fs_uuid, "and it is not the blank's");
    assert!(ext4::check(&dev).await.unwrap().is_clean(), "and the clone is a clean filesystem");
}

/// On upgrade the clone each template *recorded* as standing is deleted —
/// and only that one. A claimed clone kept its `standby-…` name (there is no
/// rename), so deleting by name would delete somebody's PVC.
#[tokio::test]
async fn retiring_standing_clones_deletes_only_the_unclaimed_one() {
    let dir = TempDir::new().unwrap();
    let state = parts(&dir).await;
    let id = sealed_template(&state, "legacy").await;
    let mint = |name: &'static str| {
        let state = state.clone();
        async move {
            template::clone_template(
                &state.volume_manager,
                &state.fstemplates,
                &id.to_string(),
                &stormblock::fs::CloneSpec::new(name),
            )
            .await
            .unwrap()
        }
    };
    let unclaimed = mint("standby-legacy-aaaaaaaa").await;
    let claimed = mint("standby-legacy-bbbbbbbb").await;
    // What a store written by #55 records: the one still waiting.
    state.fstemplates.lock().await.get_mut(&id).unwrap().standing = Some(stormblock::fs::StandingClone {
        volume_id: unclaimed.volume_id.0,
        fs_uuid: unclaimed.fs_uuid,
        size_bytes: unclaimed.size_bytes,
        verified: true,
    });

    let gone = template::retire_standing(&state.volume_manager, &state.fstemplates).await;
    assert_eq!(gone, vec![unclaimed.volume_id]);
    {
        let vm = state.volume_manager.lock().await;
        assert!(vm.get_volume(&unclaimed.volume_id).is_none(), "the unclaimed clone is gone");
        assert!(vm.get_volume(&claimed.volume_id).is_some(), "a claimed one is somebody's");
    }
    assert!(state.fstemplates.lock().await.get(&id).unwrap().standing.is_none());
    assert!(
        template::retire_standing(&state.volume_manager, &state.fstemplates).await.is_empty(),
        "idempotent"
    );
}

/// A store written before #137 still reads, and what it said about a
/// standing clone is never written back.
#[test]
fn a_store_with_a_standing_clone_still_reads_and_forgets_it() {
    let json = serde_json::json!({
        "id": Uuid::new_v4(), "name": "old", "fs": "ext4", "size_bytes": 1024,
        "state": "ready", "sealed_volume_id": Uuid::new_v4(),
        "standing": { "volume_id": Uuid::new_v4(), "size_bytes": 1024, "verified": true }
    });
    let t: stormblock::fs::FsTemplate = serde_json::from_value(json).unwrap();
    assert!(t.standing.is_some());
    let back = serde_json::to_value(&t).unwrap();
    assert!(back.get("standing").is_none(), "{back}");
    assert!(t.json().get("standing").is_none());
}

/// Over HTTP: a claim answers with a fresh clone, and the standby surface is
/// gone.
#[tokio::test]
async fn claim_over_http_mints_and_the_standby_surface_is_gone() {
    let dir = TempDir::new().unwrap();
    let state = parts(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    let id = sealed_template(&state, "http-claim").await;

    let claimed: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates/{id}/claim"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(claimed["volume_id"].is_string(), "{claimed}");
    assert_eq!(claimed["verified"], true);
    assert!(claimed.get("from_standby").is_none(), "{claimed}");

    for (method, path) in [
        (reqwest::Method::GET, "/api/v1/fstemplates/standby".to_string()),
        (reqwest::Method::POST, "/api/v1/fstemplates/standby".to_string()),
        (reqwest::Method::POST, format!("/api/v1/fstemplates/{id}/standby")),
    ] {
        let s = client.request(method.clone(), format!("{url}{path}")).send().await.unwrap().status();
        assert!(s == 404 || s == 405, "{method} {path} answered {s}");
    }
    server.abort();
}

/// A caller that stops waiting does not abandon the format (#141): the
/// create runs on its own task and finishes — ready, not stuck in
/// `awaiting_format` — whoever is still listening.
#[tokio::test]
async fn a_create_whose_caller_gives_up_still_finishes() {
    let dir = TempDir::new().unwrap();
    let state = parts(&dir).await;
    let (url, server) = start(state.clone()).await;
    let impatient = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(300))
        .build()
        .unwrap();
    // Big enough that its format takes longer than the caller waits: a
    // 100 GiB blank is over a second of metadata.
    let r = impatient
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "pvc-big", "size": "100G" }))
        .send()
        .await;
    if r.is_ok() {
        eprintln!("the format beat the caller's timeout: this run proves less than it should");
    }

    let mut state_now = String::new();
    let t0 = std::time::Instant::now();
    for _ in 0..600 {
        if let Some(t) = state.fstemplates.lock().await.find("pvc-big") {
            state_now = t.state.as_str().to_string();
            if t.state == stormblock::fs::TemplateState::Ready {
                assert!(!t.formatting);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // #173: what a 100 GiB blank's format costs (the 30 s window above is
    // what it was before first writes wrote a megabyte of zeros each).
    eprintln!("100 GiB blank ready {:.1} s after the caller gave up", t0.elapsed().as_secs_f64());
    assert_eq!(state_now, "ready", "the format finished without anyone waiting for it");
    server.abort();
}

/// A template an engine left mid-format is finished at the next start
/// (#141) — whatever the partial format wrote is discarded first — while a
/// template waiting on an external formatter is left alone.
#[tokio::test]
async fn a_template_left_mid_format_is_finished_and_an_external_one_is_not() {
    let dir = TempDir::new().unwrap();
    let state = parts(&dir).await;
    let external = |name: &'static str| {
        let mut spec = TemplateSpec::new(name, 64 * 1024 * 1024);
        spec.format_in_core = false;
        spec
    };

    // Left by an engine that stopped: flagged, with junk where a partial
    // format had got to.
    let stopped = template::create(&state.volume_manager, &state.fstemplates, &external("pvc-stopped"))
        .await
        .unwrap();
    {
        let mut s = state.fstemplates.lock().await;
        s.get_mut(&stopped.id).unwrap().formatting = true;
    }
    let raw = VolumeId(stopped.raw_volume_id.unwrap());
    let dev = state.volume_manager.lock().await.get_volume(&raw).unwrap();
    dev.write(0, &vec![0xAB; 1 << 20]).await.unwrap();
    drop(dev);

    // A store from before the flag: no filesystem, nothing serving it.
    let _legacy = template::create(&state.volume_manager, &state.fstemplates, &external("pvc-legacy"))
        .await
        .unwrap();

    // Waiting on an external formatter that has done its job but not sealed:
    // it carries a filesystem, so it is somebody's, and is left.
    let formatted = template::create(&state.volume_manager, &state.fstemplates, &external("ext-formatted"))
        .await
        .unwrap();
    let fdev = state
        .volume_manager
        .lock()
        .await
        .get_volume(&VolumeId(formatted.raw_volume_id.unwrap()))
        .unwrap();
    ext4::format(&fdev, &ext4::Ext4Params { assume_blank: true, ..Default::default() }).await.unwrap();
    drop(fdev);

    // Being formatted over an export right now: served, so left.
    let exported = template::create(&state.volume_manager, &state.fstemplates, &external("ext-exported"))
        .await
        .unwrap();
    let in_use: std::collections::HashSet<Uuid> = [exported.raw_volume_id.unwrap()].into_iter().collect();

    let done = template::resume_formats(&state.volume_manager, &state.fstemplates, &in_use).await;
    let mut names: Vec<String> = done.iter().map(|(n, _)| n.clone()).collect();
    names.sort();
    assert_eq!(names, vec!["pvc-legacy", "pvc-stopped"]);
    assert!(done.iter().all(|(_, r)| r.is_ok()), "{done:?}");

    let s = state.fstemplates.lock().await;
    for (name, want) in [
        ("pvc-stopped", "ready"),
        ("pvc-legacy", "ready"),
        ("ext-formatted", "awaiting_format"),
        ("ext-exported", "awaiting_format"),
    ] {
        assert_eq!(s.find(name).unwrap().state.as_str(), want, "{name}");
    }
    let sealed = VolumeId(s.find("pvc-stopped").unwrap().sealed_volume_id.unwrap());
    drop(s);
    let dev = state.volume_manager.lock().await.get_volume(&sealed).unwrap();
    assert!(ext4::check(&dev).await.unwrap().is_clean(), "the partial format's junk did not survive");
}

/// #76: a template is a volume that has been sealed. The sealed volume shows
/// as sealed with its filesystem on `GET /api/v1/volumes/{id}`, a clone taken
/// through any door records its parent and carries its own identity, a
/// sealed volume is cloneable by name through `from_template`, and a plain
/// volume with a filesystem on it can be sealed and cloned with no template
/// object at all.
#[tokio::test]
async fn a_template_is_a_sealed_volume_and_any_sealed_volume_clones() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    let created: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "base", "size": "64M" }))
        .send().await.unwrap().json().await.unwrap();
    let sealed: Uuid = created["template"]["sealed_volume_id"].as_str().unwrap().parse().unwrap();
    assert!(created["template"]["raw_volume_id"].is_null(), "one template, one volume");

    // The volume record says what the template used to say alone.
    let vol: serde_json::Value = client
        .get(format!("{url}/api/v1/volumes/{sealed}"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(vol["sealed"], true);
    assert_eq!(vol["fs"]["kind"], "ext4");
    assert_eq!(vol["fs"]["metadata_csum_seed"], true);
    assert_eq!(vol["fs_uuid"], created["template"]["fs_uuid"]);

    // Cloning the sealed volume directly: parent recorded, identity fresh.
    let clone: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes/{sealed}/clone"))
        .json(&serde_json::json!({ "name": "pvc-direct" }))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(clone["parent"].as_str().unwrap(), sealed.to_string());
    assert_eq!(clone["sealed"], false);
    assert_ne!(clone["fs_uuid"], vol["fs_uuid"], "a clone never shares its source's identity");
    let clone_id: Uuid = clone["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(fs_uuid_on_disk(&state, clone_id).await.to_string(), clone["fs_uuid"].as_str().unwrap());

    // The same clone via `from_template` naming the *volume* — one namespace.
    let by_name: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes"))
        .json(&serde_json::json!({ "name": "pvc-by-volume", "from_template": sealed.to_string() }))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(by_name["parent"].as_str().unwrap(), sealed.to_string());
    assert_ne!(by_name["fs_uuid"], vol["fs_uuid"]);
    assert_ne!(by_name["fs_uuid"], clone["fs_uuid"]);

    // A plain snapshot of something with a filesystem is stamped too.
    let snap: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes/snapshots"))
        .json(&serde_json::json!({ "name": "snap-of-clone", "source_volume_id": clone_id }))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(snap["parent"].as_str().unwrap(), clone_id.to_string());
    assert_ne!(snap["fs_uuid"], clone["fs_uuid"]);

    // Lineage, from the grandchild up.
    let lineage: serde_json::Value = client
        .get(format!("{url}/api/v1/volumes/{}/lineage", snap["id"].as_str().unwrap()))
        .send().await.unwrap().json().await.unwrap();
    let ids: Vec<&str> = lineage["lineage"].as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec![snap["id"].as_str().unwrap(), clone["id"].as_str().unwrap(), &sealed.to_string()]);

    // Writes to the sealed volume are refused; sealing a clone makes it a
    // golden of its own, with no template object anywhere.
    let seal: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes/{clone_id}/seal"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(seal["sealed"], true);
    let second: reqwest::Response = client
        .post(format!("{url}/api/v1/volumes/{clone_id}/clone"))
        .json(&serde_json::json!({ "name": "pvc-from-golden-2" }))
        .send().await.unwrap();
    assert_eq!(second.status(), 201);
    let second: serde_json::Value = second.json().await.unwrap();
    assert_eq!(second["parent"].as_str().unwrap(), clone_id.to_string());
    assert_ne!(second["fs_uuid"], clone["fs_uuid"]);

    // An unsealed volume cannot be cloned through the clone door.
    let refused = client
        .post(format!("{url}/api/v1/volumes/{}/clone", by_name["id"].as_str().unwrap()))
        .json(&serde_json::json!({ "name": "nope" }))
        .send().await.unwrap();
    assert_eq!(refused.status(), 409);

    server.abort();
}

/// #78: attach is a volume operation. A volume that never went through /v1
/// gets its attach parameters from `POST /api/v1/volumes/{id}/attach`, the
/// same shape /v1 returns; asking for a ublk device on a node that cannot
/// offer one is refused rather than silently downgraded.
#[tokio::test]
async fn any_engine_volume_can_be_attached_through_the_volume_door() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    let created: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "base", "size": "64M" }))
        .send().await.unwrap().json().await.unwrap();
    let sealed: Uuid = created["template"]["sealed_volume_id"].as_str().unwrap().parse().unwrap();
    let clone: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes/{sealed}/clone"))
        .json(&serde_json::json!({ "name": "pvc-1" }))
        .send().await.unwrap().json().await.unwrap();
    let clone_id = clone["id"].as_str().unwrap().to_string();

    // Nothing attached yet.
    let before: serde_json::Value = client
        .get(format!("{url}/api/v1/volumes/{clone_id}/attach"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(before["attached"], false);

    // The engine's choice with the transport turned off: nvme-tcp, /v1 shape.
    let resp = client
        .post(format!("{url}/api/v1/volumes/{clone_id}/attach"))
        .json(&serde_json::json!({}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let info: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(info["transport"], "nvme_tcp");
    assert!(info["nqn"].as_str().unwrap().starts_with("nqn."));
    assert!(info["addresses"].as_array().unwrap().len() == 1);

    // ublk explicitly, where it cannot be served: refused, not downgraded. A
    // caller that named a transport must not be given a different one and told
    // it succeeded.
    let resp = client
        .post(format!("{url}/api/v1/volumes/{clone_id}/attach"))
        .json(&serde_json::json!({ "transport": "ublk" }))
        .send().await.unwrap();
    assert_eq!(resp.status(), 409);

    // Detach is idempotent; an unknown volume is 404.
    let resp = client.delete(format!("{url}/api/v1/volumes/{clone_id}/attach")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client.delete(format!("{url}/api/v1/volumes/{clone_id}/attach")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client
        .post(format!("{url}/api/v1/volumes/{}/attach", Uuid::new_v4()))
        .json(&serde_json::json!({}))
        .send().await.unwrap();
    assert_eq!(resp.status(), 404);

    server.abort();
}

/// #655: `spec.sizeBytes` grows a volume through its object: thin, the
/// object's `status.capacityBytes` following, never smaller, never sealed.
#[tokio::test]
async fn spec_size_bytes_grows_a_volume() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    let id = state.volume_manager.lock().await.create_volume_any("registry-data", 4 << 20).await.unwrap();
    let patch = |size: u64| client.patch(format!("{url}/apis/storage.storm.io/v1/volumes/registry-data")).json(&serde_json::json!({ "spec": { "sizeBytes": size } })).send();
    let r = patch(64 << 20).await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["spec"]["sizeBytes"], 64u64 << 20);
    assert_eq!(v["status"]["capacityBytes"], 64u64 << 20);
    assert_eq!(v["status"]["lastResize"]["from"], 4u64 << 20);
    assert_eq!(v["status"]["lastResize"]["device"], "no ublk device here");
    assert!(v["status"]["lastResize"]["filesystem"].as_str().unwrap().contains("grown by the service that mounts it"), "{v}");
    let text = serde_json::to_string(&v).unwrap();
    assert!(text.contains(r#""storm.io/name":"registry-data""#) && text.contains(r#""sizeBytes":67108864"#), "the proof's shape: {text}");
    {
        let vm = state.volume_manager.lock().await;
        let h = vm.get_volume_handle(&id).unwrap();
        assert_eq!(stormblock::drive::BlockDevice::capacity_bytes(&*h), 64 << 20);
    }
    assert_eq!(patch(8 << 20).await.unwrap().status(), 422, "never smaller");
    let same = patch(64 << 20).await.unwrap();
    assert_eq!(same.status(), 200, "the same size is no change");
    state.volume_manager.lock().await.seal_volume(id, None).await.unwrap();
    assert_eq!(patch(128 << 20).await.unwrap().status(), 409, "a sealed volume is not grown");
    server.abort();
}

/// #883: a volume whose ublk device cannot be told the new size stays the
/// size it was, by every door, and the refusal says why. (A boot device was
/// not found at all, and the volume grew without it.)
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_volume_whose_device_cannot_follow_is_not_grown() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    let id = state.volume_manager.lock().await.create_volume_any("ironprom-data", 4 << 20).await.unwrap();
    // A boot device with no server here: nothing can tell it a size.
    state.ublk_exports.lock().await.record_adopted(&id.0.to_string(), "/dev/ublkb9".into());
    let r = client
        .patch(format!("{url}/apis/storage.storm.io/v1/volumes/ironprom-data"))
        .json(&serde_json::json!({ "spec": { "sizeBytes": 64u64 << 20 } }))
        .send().await.unwrap();
    assert_eq!(r.status(), 409);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["reason"], "DeviceCannotFollow", "{v}");
    assert!(v["message"].as_str().unwrap().contains("/dev/ublkb9"), "{v}");
    let r = client
        .patch(format!("{url}/api/v1/volumes/{}/resize", id.0))
        .json(&serde_json::json!({ "new_size": "64M" }))
        .send().await.unwrap();
    assert_eq!(r.status(), 409, "{}", r.text().await.unwrap());
    let h = state.volume_manager.lock().await.get_volume_handle(&id).unwrap();
    assert_eq!(stormblock::drive::BlockDevice::capacity_bytes(&*h), 4 << 20, "the size it was");
    server.abort();
}

/// #649: the Volume object says who owns a clone, what it is and whether
/// it is in use, as the REST listing does; `storm.io/owner-kind` selects by
/// owner, `!storm.io/owner-kind` and `?unowned=true` the orphans; with
/// `[owners] require_on_clone` a clone that names no owner is refused, by
/// every door.
#[tokio::test]
async fn the_volume_object_carries_its_owner() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    let created: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "base", "size": "64M" }))
        .send().await.unwrap().json().await.unwrap();
    assert!(created["template"]["sealed_volume_id"].is_string(), "{created}");
    let owned: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates/base/clone"))
        .json(&serde_json::json!({ "name": "fastetcd-data", "owner": { "kind": "Pod", "namespace": "kube-system", "name": "fastetcd-0", "uid": "u-1" } }))
        .send().await.unwrap().json().await.unwrap();
    let owned_id = owned["volume_id"].as_str().expect("cloned").to_string();
    let bare: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates/base/clone"))
        .json(&serde_json::json!({ "name": "nobodys" }))
        .send().await.unwrap().json().await.unwrap();
    let bare_id = bare["volume_id"].as_str().expect("cloned without an owner while the flag is off").to_string();

    let v: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1/volumes/{owned_id}")).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["status"]["owner"], serde_json::json!({ "kind": "Pod", "namespace": "kube-system", "name": "fastetcd-0", "uid": "u-1" }));
    assert_eq!(v["status"]["consumer"]["name"], "fastetcd-0");
    assert_eq!(v["status"]["kind"], "volume");
    assert_eq!(v["status"]["inUse"], false);
    assert_eq!(v["status"]["attachments"], serde_json::json!([]));
    assert_eq!(v["metadata"]["labels"]["storm.io/owner-kind"], "Pod");
    assert_eq!(v["metadata"]["labels"]["storm.io/kind"], "volume");
    let text = serde_json::to_string(&v).unwrap();
    assert!(text.contains(r#""owner":{"kind":"Pod""#), "the proof's shape: {text}");
    assert_eq!(v["status"]["attach"], serde_json::json!([]), "#658: a list, empty when nothing serves it");
    // #658: a device the engine serves but did not create in this process (a
    // boot device it adopted) is an attachment on the object too.
    state.ublk_exports.lock().await.record_adopted(&owned_id, "/dev/ublkb7".into());
    let a: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1/volumes/{owned_id}")).send().await.unwrap().json().await.unwrap();
    assert_eq!(a["status"]["inUse"], true, "{a}");
    assert_eq!(a["status"]["attach"][0]["transport"], "ublk");
    assert_eq!(a["status"]["attach"][0]["device"], "/dev/ublkb7");
    assert_eq!(a["status"]["attach"][0]["deviceHint"], "/dev/ublkb7");
    assert_eq!(a["status"]["attachments"][0]["device"], "/dev/ublkb7");
    assert!(serde_json::to_string(&a).unwrap().contains(r#""attach":[{"#), "the proof's shape");
    let b: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1/volumes/{bare_id}")).send().await.unwrap().json().await.unwrap();
    assert!(b["status"]["owner"].is_null() && b["metadata"]["labels"].get("storm.io/owner-kind").is_none());

    let names = |l: &serde_json::Value| -> Vec<String> { l["items"].as_array().unwrap().iter().map(|i| i["metadata"]["name"].as_str().unwrap().to_string()).collect() };
    let pods: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1/volumes?labelSelector=storm.io/owner-kind=Pod")).send().await.unwrap().json().await.unwrap();
    assert_eq!(names(&pods), vec![owned_id.clone()]);
    let orphans: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1/volumes?labelSelector=!storm.io/owner-kind,storm.io/kind=volume")).send().await.unwrap().json().await.unwrap();
    assert_eq!(names(&orphans), vec![bare_id.clone()]);
    let unowned: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1/volumes?unowned=true")).send().await.unwrap().json().await.unwrap();
    let u = names(&unowned);
    assert!(u.contains(&bare_id) && !u.contains(&owned_id), "{u:?}");
    // The cleanup's findings: the ownerless clone with its size and parent,
    // nothing deleted.
    let f: serde_json::Value = client.get(format!("{url}/api/v1/volumes/unowned")).send().await.unwrap().json().await.unwrap();
    assert_eq!(f["count"], 1, "{f}");
    assert_eq!(f["items"][0]["id"], bare_id.as_str());
    assert_eq!(f["items"][0]["name"], "nobodys");
    assert!(f["items"][0]["parent"].is_string() && f["items"][0]["in_use"] == false, "{f}");
    assert_eq!(f["require_on_clone"], false);
    let again: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1/volumes/{bare_id}")).send().await.unwrap().json().await.unwrap();
    assert_eq!(again["metadata"]["name"], bare_id.as_str(), "a finding is not deleted");
    server.abort();

    // The flag on: every door refuses a clone that names no owner.
    let dir = TempDir::new().unwrap();
    let state = setup_with(&dir, |c| c.owners.require_on_clone = true).await;
    let (url, server) = start(state.clone()).await;
    client.post(format!("{url}/api/v1/fstemplates")).json(&serde_json::json!({ "name": "base", "size": "64M" })).send().await.unwrap();
    for (path, body) in [
        ("api/v1/fstemplates/base/clone", serde_json::json!({ "name": "a" })),
        ("api/v1/fstemplates/base/claim", serde_json::json!({})),
        ("api/v1/volumes", serde_json::json!({ "name": "b", "from_template": "base" })),
        ("api/v1/volumes/fstemplate-base-raw/clone", serde_json::json!({ "name": "c" })),
    ] {
        let r = client.post(format!("{url}/{path}")).json(&body).send().await.unwrap();
        assert_eq!(r.status(), 422, "{path}");
        let e: serde_json::Value = r.json().await.unwrap();
        assert!(e["error"].as_str().unwrap_or_default().contains("a clone names its owner"), "{path}: {e}");
    }
    let ok = client
        .post(format!("{url}/api/v1/fstemplates/base/clone"))
        .json(&serde_json::json!({ "name": "d", "owner": { "kind": "Pod", "namespace": "default", "name": "p" } }))
        .send().await.unwrap();
    assert_eq!(ok.status(), 201);
    server.abort();
}

/// #80: the engine serves its own Kubernetes-shaped resources. Discovery
/// names the group and its kinds; a sealed golden shows up as a `Volume`
/// with spec/status; get works by uuid or by name; a spec patch is a verb;
/// drives, slabs and nodes list; and a watch opens with ADDED events.
#[tokio::test]
async fn the_engine_serves_kubernetes_shaped_resources() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    let apis: serde_json::Value = client.get(format!("{url}/apis")).send().await.unwrap().json().await.unwrap();
    assert_eq!(apis["kind"], "APIGroupList");
    assert_eq!(apis["groups"][0]["name"], "storage.storm.io");
    let res: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1")).send().await.unwrap().json().await.unwrap();
    assert_eq!(res["kind"], "APIResourceList");
    let names: Vec<&str> = res["resources"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["volumes", "slabs", "drives", "nodes", "replications"]);

    let created: serde_json::Value = client
        .post(format!("{url}/api/v1/fstemplates"))
        .json(&serde_json::json!({ "name": "base", "size": "64M" }))
        .send().await.unwrap().json().await.unwrap();
    let sealed = created["template"]["sealed_volume_id"].as_str().unwrap().to_string();

    let vols: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1/volumes")).send().await.unwrap().json().await.unwrap();
    assert_eq!(vols["kind"], "VolumeList");
    assert_eq!(vols["apiVersion"], "storage.storm.io/v1");
    let v = vols["items"].as_array().unwrap().iter().find(|v| v["metadata"]["name"] == sealed).expect("the golden is a Volume");
    assert_eq!(v["kind"], "Volume");
    assert_eq!(v["spec"]["sealed"], true);
    assert_eq!(v["spec"]["fs"]["kind"], "ext4");
    assert_eq!(v["status"]["health"], "healthy");
    assert_eq!(v["metadata"]["labels"]["storm.io/name"], "fstemplate-base-raw");

    // By name as well as by uuid, and a label selector.
    let by_name: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1/volumes/fstemplate-base-raw")).send().await.unwrap().json().await.unwrap();
    assert_eq!(by_name["metadata"]["name"], sealed);
    let sel: serde_json::Value = client
        .get(format!("{url}/apis/storage.storm.io/v1/volumes?labelSelector=storm.io/name=fstemplate-base-raw"))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(sel["items"].as_array().unwrap().len(), 1);
    let missing = client.get(format!("{url}/apis/storage.storm.io/v1/volumes/nope")).send().await.unwrap();
    assert_eq!(missing.status(), 404);
    let body: serde_json::Value = missing.json().await.unwrap();
    assert_eq!(body["kind"], "Status");
    assert_eq!(body["reason"], "NotFound");

    // A spec patch is a verb: unseal, then seal again.
    let patched: serde_json::Value = client
        .patch(format!("{url}/apis/storage.storm.io/v1/volumes/{sealed}"))
        .json(&serde_json::json!({ "spec": { "sealed": false } }))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(patched["spec"]["sealed"], false);
    let bad = client
        .patch(format!("{url}/apis/storage.storm.io/v1/volumes/{sealed}"))
        .json(&serde_json::json!({ "spec": { "redundancy": "raid9" } }))
        .send().await.unwrap();
    assert_eq!(bad.status(), 422);
    client
        .patch(format!("{url}/apis/storage.storm.io/v1/volumes/{sealed}"))
        .json(&serde_json::json!({ "spec": { "sealed": true } }))
        .send().await.unwrap();

    let slabs: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1/slabs")).send().await.unwrap().json().await.unwrap();
    assert_eq!(slabs["kind"], "SlabList");
    assert_eq!(slabs["items"].as_array().unwrap().len(), 1);
    assert!(slabs["items"][0]["spec"]["domain"].as_str().unwrap().starts_with("drive="));
    let nodes: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1/nodes")).send().await.unwrap().json().await.unwrap();
    assert_eq!(nodes["kind"], "NodeList");
    assert!(nodes["items"].as_array().unwrap().iter().any(|n| n["status"]["local"] == true));
    let drives: serde_json::Value = client.get(format!("{url}/apis/storage.storm.io/v1/drives")).send().await.unwrap().json().await.unwrap();
    assert_eq!(drives["kind"], "DriveList");

    // A watch opens with what exists.
    let mut resp = client.get(format!("{url}/apis/storage.storm.io/v1/volumes?watch=1")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let first = resp.chunk().await.unwrap().expect("an ADDED event");
    let line = String::from_utf8_lossy(&first);
    let ev: serde_json::Value = serde_json::from_str(line.lines().next().unwrap()).unwrap();
    assert_eq!(ev["type"], "ADDED");
    assert_eq!(ev["object"]["kind"], "Volume");

    server.abort();
}

/// A VM disk becomes a golden: a qcow2 (with an MBR disk inside, as a cloud
/// image would carry) is imported through the job API, only its allocated
/// clusters are written, the result is sealed with `fs.kind = mbr`, and a
/// clone gets its own disk signature. No filesystem the engine writes is
/// involved anywhere.
#[tokio::test]
async fn a_qcow2_disk_image_imports_into_a_sealed_golden_and_clones_with_its_own_identity() {
    use stormblock::image::decode::qcow2::testimg::{self, C};

    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    // Cluster 0: an MBR with one partition; cluster 3: some "filesystem".
    let mut mbr = vec![0u8; 4096];
    mbr[440..444].copy_from_slice(&0xCAFE_F00Du32.to_le_bytes());
    mbr[446 + 4] = 0x83;
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    let payload: Vec<u8> = (0..4096).map(|i| (i % 199) as u8).collect();
    let img = testimg::build(12, &[C::Data(mbr), C::Hole, C::Zero, C::Compressed(payload.clone())]);
    let path = dir.path().join("cloud.img"); // a cloud image called .img is a qcow2
    std::fs::write(&path, &img).unwrap();

    let job: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes/import"))
        .json(&serde_json::json!({ "name": "cloud-golden", "file": path.to_str().unwrap() }))
        .send().await.unwrap().json().await.unwrap();
    let id = job["id"].as_str().unwrap().to_string();
    // Until the job ends, not a wall clock sized for an idle box (#173):
    // a full suite on a shared one took longer than 5 s.
    let mut st = job;
    for _ in 0..4800 {
        if st["state"] == "done" || st["state"] == "failed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        st = client.get(format!("{url}/api/v1/volumes/import/{id}")).send().await.unwrap().json().await.unwrap();
    }
    assert_eq!(st["state"], "done", "{st}");
    assert_eq!(st["format"], "qcow2", "detected by magic, not by the .img name");
    assert_eq!(st["virtual_size"], 4 * 4096);
    assert_eq!(st["written_bytes"], 2 * 4096, "only the two clusters with data");
    assert_eq!(st["fs"]["kind"], "mbr");
    assert_eq!(st["lba"], 512, "an MBR disk is presented at the 512 it was laid in (#110)");
    let vol = st["volume_id"].as_str().unwrap().to_string();

    let v: serde_json::Value = client.get(format!("{url}/api/v1/volumes/{vol}")).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["sealed"], true);
    assert_eq!(v["fs"]["kind"], "mbr");
    assert_eq!(v["lba"], 512);
    let golden_sig = v["fs_uuid"].as_str().unwrap().to_string();

    let clone: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes/{vol}/clone"))
        .json(&serde_json::json!({ "name": "vm-1" }))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(clone["parent"].as_str().unwrap(), vol);
    assert_ne!(clone["fs_uuid"].as_str().unwrap(), golden_sig, "a clone is its own disk");
    assert_eq!(clone["lba"], 512, "and is presented as its golden is");
    // The clone's content is the image's: the compressed cluster came through.
    let clone_id: Uuid = clone["id"].as_str().unwrap().parse().unwrap();
    let dev = state.volume_manager.lock().await.get_volume(&VolumeId(clone_id)).unwrap();
    let mut buf = vec![0u8; 4096];
    dev.read(3 * 4096, &mut buf).await.unwrap();
    assert_eq!(buf, payload);
    dev.read(4096, &mut buf).await.unwrap();
    assert!(buf.iter().all(|&b| b == 0), "a hole reads as zeros");

    // An unsupported format says so, up front.
    let bad = client
        .post(format!("{url}/api/v1/volumes/import"))
        .json(&serde_json::json!({ "name": "x", "file": "/nowhere", "format": "vhd" }))
        .send().await.unwrap();
    assert_eq!(bad.status(), 400);

    server.abort();
}

/// Import `img` through the job API and wait for it; the final status.
async fn import(client: &reqwest::Client, url: &str, body: serde_json::Value) -> serde_json::Value {
    let job: serde_json::Value = client
        .post(format!("{url}/api/v1/volumes/import"))
        .json(&body)
        .send().await.unwrap().json().await.unwrap();
    let id = job["id"].as_str().unwrap().to_string();
    let mut st = job;
    for _ in 0..400 {
        if st["state"] == "done" || st["state"] == "failed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        st = client.get(format!("{url}/api/v1/volumes/import/{id}")).send().await.unwrap().json().await.unwrap();
    }
    st
}

/// #110: imported media are presented at the block they were authored for,
/// and every byte of them is addressable. An ISO and a GPT image at 512
/// come out at 512 (Linux's isofs refused 4096, and a 512 GPT read at 4096
/// has no partitions); a 4Kn GPT stays 4096; anything else is 4096 with its
/// size a whole number of blocks. A clone is presented as its golden is.
#[tokio::test]
async fn imported_media_are_presented_at_the_block_they_were_authored_for() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    // An ISO of 1649 sectors of 2048: 3,377,152 bytes, not a multiple of
    // 4096, the size the issue lost the tail of.
    let mut iso = vec![0u8; 1649 * 2048];
    iso[0x8000] = 1;
    iso[0x8001..0x8006].copy_from_slice(b"CD001");
    iso[0x8000 + 40..0x8000 + 46].copy_from_slice(b"STORMI");
    let tail: Vec<u8> = (0..2048).map(|i| (i % 251) as u8 | 1).collect();
    let n = iso.len();
    iso[n - 2048..].copy_from_slice(&tail);
    // A GPT laid at 512 (header at byte 512), and one laid at 4096.
    let gpt_image = |bs: u32| {
        let g = stormblock::pallet::gpt::Gpt::create_for(bs, 4 << 20);
        let (head, tail) = g.render();
        let mut img = vec![0u8; 4 << 20];
        img[..head.len()].copy_from_slice(&head);
        let at = g.tail_offset() as usize;
        img[at..at + tail.len()].copy_from_slice(&tail);
        img
    };
    let gpt512 = gpt_image(512);
    let gpt4k = gpt_image(4096);
    // Raw bytes of no shape, of an odd size.
    let raw: Vec<u8> = (0..10_000u32).map(|i| (i % 7) as u8 + 1).collect();

    let mut cases = vec![];
    for (name, bytes, ask, lba, size) in [
        ("iso", &iso, None, 512u64, 1649 * 2048u64),
        ("gpt512", &gpt512, None, 512, 4 << 20),
        ("gpt4k", &gpt4k, None, 4096, 4 << 20),
        ("raw", &raw, None, 4096, 12_288),
        ("iso-as-4k", &iso, Some(4096u32), 4096, 3_379_200),
    ] {
        let path = dir.path().join(format!("{name}.bin"));
        std::fs::write(&path, bytes).unwrap();
        let mut body = serde_json::json!({ "name": name, "file": path.to_str().unwrap(), "format": "raw" });
        if let Some(a) = ask {
            body["lba"] = a.into();
        }
        let st = import(&client, &url, body).await;
        assert_eq!(st["state"], "done", "{name}: {st}");
        assert_eq!(st["lba"], lba, "{name}: {st}");
        let vol: Uuid = st["volume_id"].as_str().unwrap().parse().unwrap();
        let clone: serde_json::Value = client
            .post(format!("{url}/api/v1/volumes/{vol}/clone"))
            .json(&serde_json::json!({ "name": format!("{name}-clone") }))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(clone["lba"], lba, "{name}: a clone is presented as its golden is: {clone}");
        cases.push((name, vol, clone["id"].as_str().unwrap().parse::<Uuid>().unwrap(), lba, size));
    }
    for (name, vol, clone, lba, size) in cases {
        let vm = state.volume_manager.lock().await;
        for id in [vol, clone] {
            let dev = vm.get_volume(&VolumeId(id)).unwrap();
            assert_eq!(dev.block_size() as u64, lba, "{name}");
            assert_eq!(dev.capacity_bytes(), size, "{name}: a whole number of blocks, nothing cut");
            assert_eq!(dev.capacity_bytes() % lba, 0, "{name}");
        }
        if name == "iso" {
            // The last sector, the one a 4096 export used to drop.
            let dev = vm.get_volume(&VolumeId(clone)).unwrap();
            let mut buf = vec![0u8; 2048];
            dev.read(size - 2048, &mut buf).await.unwrap();
            assert_eq!(buf, tail);
        }
    }

    let bad = client
        .post(format!("{url}/api/v1/volumes/import"))
        .json(&serde_json::json!({ "name": "x", "file": "/nowhere", "lba": 1024 }))
        .send().await.unwrap();
    assert_eq!(bad.status(), 400);
    server.abort();
}

/// A server that sends at most 64 KiB of an image per connection and hangs
/// up, resuming from a `Range`; `/missing` answers 404.
async fn stingy_server(body: Vec<u8>) -> (String, std::sync::Arc<std::sync::atomic::AtomicU32>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let gets = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let counted = gets.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let body = body.clone();
            let counted = counted.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let got = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..got]).to_ascii_lowercase();
                if req.contains(" /missing ") {
                    let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
                    return;
                }
                if req.starts_with("head ") {
                    let _ = s
                        .write_all(format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\naccept-ranges: bytes\r\nconnection: close\r\n\r\n", body.len()).as_bytes())
                        .await;
                    return;
                }
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let from = req
                    .lines()
                    .find_map(|l| l.strip_prefix("range: bytes="))
                    .and_then(|r| r.trim().trim_end_matches('-').parse::<usize>().ok());
                let head = match from {
                    None => format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len()),
                    Some(f) => format!(
                        "HTTP/1.1 206 Partial\r\ncontent-length: {}\r\ncontent-range: bytes {f}-{}/{}\r\nconnection: close\r\n\r\n",
                        body.len() - f,
                        body.len() - 1,
                        body.len()
                    ),
                };
                let f = from.unwrap_or(0);
                let _ = s.write_all(head.as_bytes()).await;
                // A flaky mirror: 64 KiB, then the connection drops.
                let _ = s.write_all(&body[f..(f + 65536).min(body.len())]).await;
            });
        }
    });
    (format!("http://{addr}"), gets)
}

/// #125: an import from a URL survives a mirror that drops the connection
/// every 64 KiB, far more often than the retry limit, on both paths (raw
/// streamed, and staged to a file), because each drop came after progress
/// and resumes with a `Range`. A failed import says which phase failed.
#[tokio::test]
async fn an_import_from_a_dropping_mirror_resumes_and_a_failure_names_its_phase() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    // 640 KiB: ten connections, nine drops.
    let image: Vec<u8> = (0..640 * 1024u32).map(|i| (i % 253) as u8 | 1).collect();
    let (mirror, gets) = stingy_server(image.clone()).await;

    for (name, format) in [("streamed", Some("raw")), ("staged", None)] {
        gets.store(0, std::sync::atomic::Ordering::SeqCst);
        let mut body = serde_json::json!({ "name": name, "url": format!("{mirror}/image.img") });
        if let Some(f) = format {
            body["format"] = f.into();
        }
        let st = import(&client, &url, body).await;
        assert_eq!(st["state"], "done", "{name}: {st}");
        assert!(st.get("phase").is_none(), "{name}: {st}");
        let n = gets.load(std::sync::atomic::Ordering::SeqCst);
        assert!(n >= 10, "{name}: only {n} GETs: the drops were not exercised");
        let vol: Uuid = st["volume_id"].as_str().unwrap().parse().unwrap();
        let dev = state.volume_manager.lock().await.get_volume(&VolumeId(vol)).unwrap();
        let mut got = vec![0u8; image.len()];
        dev.read(0, &mut got).await.unwrap();
        assert!(got == image, "{name}: the volume holds the image whole after {n} GETs");
    }

    // The source broke: `fetch`.
    let st = import(&client, &url, serde_json::json!({ "name": "gone", "url": format!("{mirror}/missing"), "format": "raw" })).await;
    assert_eq!(st["state"], "failed", "{st}");
    assert_eq!(st["phase"], "fetch", "{st}");
    let st = import(&client, &url, serde_json::json!({ "name": "gone2", "url": format!("{mirror}/missing") })).await;
    assert_eq!((st["state"].as_str(), st["phase"].as_str()), (Some("failed"), Some("fetch")), "{st}");
    // The bytes are not what they say: `verify`.
    let bad = dir.path().join("bad.qcow2");
    let mut q = b"QFI\xfb".to_vec();
    q.extend_from_slice(&[0xff; 600]);
    std::fs::write(&bad, &q).unwrap();
    let st = import(&client, &url, serde_json::json!({ "name": "bad", "file": bad.to_str().unwrap() })).await;
    assert_eq!((st["state"].as_str(), st["phase"].as_str()), (Some("failed"), Some("verify")), "{st}");
    server.abort();
}

/// #112: a volume's `{id}` routes take its name as well as its id. An
/// existing volume is never a 400, a missing one is a 404, and a name two
/// volumes share is a 409 that names both.
#[tokio::test]
async fn a_volume_is_found_by_name_and_an_ambiguous_name_is_refused() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let c = reqwest::Client::new();

    let created: serde_json::Value = c
        .post(format!("{url}/api/v1/volumes"))
        .json(&serde_json::json!({"name": "golden-stormdrive", "size": "64M"}))
        .send().await.unwrap().json().await.unwrap();
    let id = created["id"].as_str().unwrap().to_string();

    // By name, the routes the fleet polls and acts through.
    let got: serde_json::Value =
        c.get(format!("{url}/api/v1/volumes/golden-stormdrive")).send().await.unwrap().json().await.unwrap();
    assert_eq!(got["id"], id.as_str(), "{got}");
    for path in ["health", "lineage", "access", "attach"] {
        let r = c.get(format!("{url}/api/v1/volumes/golden-stormdrive/{path}")).send().await.unwrap();
        assert_ne!(r.status(), 400, "{path} by name");
        assert_ne!(r.status(), 404, "{path} by name");
    }
    let r = c.post(format!("{url}/api/v1/volumes/golden-stormdrive/seal")).json(&serde_json::json!({"force": true})).send().await.unwrap();
    assert!(r.status().is_success(), "seal by name: {}", r.status());
    let r = c.post(format!("{url}/api/v1/volumes/golden-stormdrive/clone")).json(&serde_json::json!({"name": "vm-1"})).send().await.unwrap();
    assert!(r.status().is_success(), "clone by name: {}", r.status());

    // Not there: 404, by name and by an unknown id alike.
    let r = c.get(format!("{url}/api/v1/volumes/no-such-volume")).send().await.unwrap();
    assert_eq!(r.status(), 404);
    let r = c.get(format!("{url}/api/v1/volumes/{}", Uuid::new_v4())).send().await.unwrap();
    assert_eq!(r.status(), 404);
    let r = c.delete(format!("{url}/api/v1/volumes/no-such-volume")).send().await.unwrap();
    assert_eq!(r.status(), 404);

    // Two volumes, one name: refused, both named, neither picked.
    let (a, b) = {
        let mut vm = state.volume_manager.lock().await;
        (vm.create_volume_any("twin", 1 << 20).await.unwrap(), vm.create_volume_any("twin", 1 << 20).await.unwrap())
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if c.get(format!("{url}/api/v1/volumes/twin")).send().await.unwrap().status() == 409 { break; }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("directly created twins reached the read table");
    for r in [
        c.get(format!("{url}/api/v1/volumes/twin")).send().await.unwrap(),
        c.delete(format!("{url}/api/v1/volumes/twin")).send().await.unwrap(),
        c.post(format!("{url}/api/v1/volumes/twin/clone")).json(&serde_json::json!({"name": "x"})).send().await.unwrap(),
    ] {
        assert_eq!(r.status(), 409);
        let msg = r.text().await.unwrap();
        assert!(msg.contains(&a.0.to_string()) && msg.contains(&b.0.to_string()), "{msg}");
    }
    // By id, each is its own.
    let got: serde_json::Value = c.get(format!("{url}/api/v1/volumes/{}", a.0)).send().await.unwrap().json().await.unwrap();
    assert_eq!(got["id"], a.0.to_string().as_str());

    // Delete by name, then it is gone.
    let r = c.delete(format!("{url}/api/v1/volumes/vm-1")).send().await.unwrap();
    assert!(r.status().is_success(), "delete by name: {}", r.status());
    let r = c.get(format!("{url}/api/v1/volumes/vm-1")).send().await.unwrap();
    assert_eq!(r.status(), 404);
    server.abort();
}

/// #281 (rustkube-node#140): a `ready` template whose sealed volume is gone
/// is not ready. Its store outlives the volume (here the volume is deleted
/// under it, as a delete cut short or a reclaim would); after a restart — the
/// store read back from the data directory and checked, as the engine does at
/// startup — it lists as `broken` with the reason, every clone and claim of
/// it answers one clear 409, and it can be deleted and minted again. A ready
/// template whose volume is there but unsealed is re-sealed, not broken.
/// #358: the Dell's engine did not answer `GET /api/v1/fstemplates` within
/// 30 s while sbregistry built test images. The listing looked for each
/// template's sealed volume under the volume manager's lock, once per
/// template, and that lock is held through every create, clone and delete's
/// durable persist. Now it answers with the manager held the whole time,
/// and still says which template's volume is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_template_listing_answers_while_the_volume_manager_is_held() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let mut ids = Vec::new();
    for i in 0..6 {
        ids.push(sealed_template(&state, &format!("pvc-ext4j-{i}m")).await);
    }
    let gone = {
        let s = state.fstemplates.lock().await;
        VolumeId(s.get(&ids[0]).unwrap().sealed_volume_id.unwrap())
    };
    state.volume_manager.lock().await.delete_volume(gone).await.unwrap();
    let (base, server) = start(state.clone()).await;

    // Held by "a persist on a slow disk" for the whole of the requests.
    let held = state.volume_manager.clone().lock_owned().await;
    let c = reqwest::Client::new();
    let t0 = std::time::Instant::now();
    let r = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        c.get(format!("{base}/api/v1/fstemplates")).send(),
    )
    .await
    .expect("the listing waited on the volume manager")
    .unwrap();
    assert!(r.status().is_success());
    let v: serde_json::Value = r.json().await.unwrap();
    let items = v["items"].as_array().unwrap();
    // #663: a template whose volume is gone is not listed (it is being made
    // whole in the background), never `broken`.
    assert_eq!(items.len(), 5, "{v}");
    let by = |n: &str| items.iter().find(|t| t["name"] == n).unwrap().clone();
    assert!(items.iter().all(|t| t["name"] != "pvc-ext4j-0m"), "a gone volume is not listed: {v}");
    assert_eq!(by("pvc-ext4j-1m")["state"], "ready", "{v}");
    let one = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        c.get(format!("{base}/api/v1/fstemplates/pvc-ext4j-2m")).send(),
    )
    .await
    .expect("a GET of one template waited on the volume manager")
    .unwrap();
    assert!(one.status().is_success());
    assert!(t0.elapsed() < std::time::Duration::from_secs(5), "{:?}", t0.elapsed());
    drop(held);
    server.abort();
}

/// #663 (#281, server8): a template is its sealed volume, never kept
/// `broken`. After a restart (the store read back and checked, as at
/// startup):
/// - a plain blank whose volume is gone (an install re-laid the half it was
///   in) is minted again, under the same id;
/// - a template whose name the slabs carry a blank of (the release's
///   `<name>.golden`, re-laid under a new id) takes that blank, one record of
///   the name;
/// - one that cannot be minted from its record (seeded) is dropped;
/// - one whose volume is there but unsealed is sealed again.
/// The listing never says `broken`, and a clone of a template whose volume
/// went since is made whole inline.
#[tokio::test]
async fn a_template_whose_volume_is_gone_is_made_whole() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let gone = sealed_template(&state, "pvc-ext4j-64m").await;
    let unsealed = sealed_template(&state, "pvc-unsealed").await;
    let (gone_vol, unsealed_vol, mut seeded, mut sixteen) = {
        let s = state.fstemplates.lock().await;
        let g = s.get(&gone).unwrap().clone();
        (VolumeId(g.sealed_volume_id.unwrap()), VolumeId(s.get(&unsealed).unwrap().sealed_volume_id.unwrap()), g.clone(), g)
    };
    // A seeded template and a pvc-ext4j-16m whose volumes are not here.
    seeded.id = Uuid::new_v4();
    seeded.name = "seeded".into();
    seeded.seeded = vec!["/etc/boot.toml".into()];
    seeded.sealed_volume_id = Some(Uuid::new_v4());
    sixteen.id = Uuid::new_v4();
    sixteen.name = "pvc-ext4j-16m".into();
    sixteen.sealed_volume_id = Some(Uuid::new_v4());
    {
        let mut s = state.fstemplates.lock().await;
        s.insert(seeded.clone());
        s.insert(sixteen.clone());
        s.persist();
    }
    // The release's blank of that name, re-laid under a new id.
    let golden16 = {
        let mut vm = state.volume_manager.lock().await;
        let id = vm.create_volume_any("pvc-ext4j-16m.golden", 16 << 20).await.unwrap();
        vm.mark_template(id);
        vm.seal_volume(id, None).await.unwrap();
        id
    };
    {
        let mut vm = state.volume_manager.lock().await;
        vm.delete_volume(gone_vol).await.unwrap();
        vm.unseal_volume(unsealed_vol).await.unwrap();
    }
    stormblock::mgmt::api::fstemplates::adopt_slab_templates(&state).await;
    {
        let s = state.fstemplates.lock().await;
        let named: Vec<_> = s.templates.iter().filter(|t| t.name == "pvc-ext4j-16m").collect();
        assert_eq!(named.len(), 1, "one record of a name");
        assert_eq!(named[0].sealed_volume_id, Some(golden16.0), "the slabs' blank from now on");
        assert_eq!(named[0].id, sixteen.id);
    }

    // Restart: the store from the data directory, checked as at startup.
    *state.fstemplates.lock().await = stormblock::fs::TemplateStore::load(dir.path());
    let settled = template::reconcile(&state.volume_manager, &state.fstemplates).await;
    let what = |n: &str| settled.iter().find(|(name, _, _)| name == n).map(|(_, why, s)| (why.clone(), s.clone()));
    let (why, s) = what("pvc-ext4j-64m").expect("the gone one settled");
    assert!(why.contains("missing"), "{why}");
    assert!(matches!(s, template::Settled::Reminted(_)), "{s:?}");
    let (_, s) = what("seeded").expect("the seeded one settled");
    assert!(matches!(s, template::Settled::Dropped(_)), "{s:?}");
    assert!(what("pvc-unsealed").is_none(), "an unsealed volume is sealed again, not settled");
    assert!(state.volume_manager.lock().await.is_sealed(&unsealed_vol));
    {
        let s = state.fstemplates.lock().await;
        let t = s.by_name("pvc-ext4j-64m").unwrap();
        assert_eq!((t.id, t.state), (gone, stormblock::fs::TemplateState::Ready), "the same id, ready");
        let v = VolumeId(t.sealed_volume_id.unwrap());
        assert_ne!(v, gone_vol);
        assert!(state.volume_manager.lock().await.is_sealed(&v));
        assert!(s.by_name("seeded").is_none(), "dropped");
    }
    assert!(template::reconcile(&state.volume_manager, &state.fstemplates).await.is_empty(), "whole: nothing to settle");

    let (base, server) = start(state.clone()).await;
    let c = reqwest::Client::new();
    let v: serde_json::Value = c.get(format!("{base}/api/v1/fstemplates")).send().await.unwrap().json().await.unwrap();
    let items = v["items"].as_array().unwrap();
    assert!(items.iter().all(|t| t["state"] == "ready" && t.get("broken").is_none()), "{v}");
    for path in [format!("{base}/api/v1/fstemplates/{gone}/clone"), format!("{base}/api/v1/fstemplates/{unsealed}/clone")] {
        let r = c.post(&path).json(&serde_json::json!({"name": format!("pvc-{}", Uuid::new_v4().simple())})).send().await.unwrap();
        assert!(r.status().is_success(), "{path}: {}", r.text().await.unwrap());
    }
    // Its volume gone again while running: a claim makes it whole inline.
    let v = VolumeId(state.fstemplates.lock().await.get(&gone).unwrap().sealed_volume_id.unwrap());
    state.volume_manager.lock().await.delete_volume(v).await.unwrap();
    let r = c.post(format!("{base}/api/v1/fstemplates/pvc-ext4j-64m/claim")).json(&serde_json::json!({})).send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let r = c.post(format!("{base}/api/v1/fstemplates/seeded/clone")).json(&serde_json::json!({"name": "x"})).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 404, "a dropped template is not there");
    // Health says the ladder.
    let h: serde_json::Value = c.get(format!("{base}/api/v1/health")).send().await.unwrap().json().await.unwrap();
    assert_eq!(h["fstemplates"]["ladder"], "pvc-ladder: 3 of 3 ready", "{}", h["fstemplates"]);
    server.abort();
}

/// #349 (stormblock-registry#104): `role` on `POST /api/v1/volumes/import`
/// places the golden in that half. On a node with both halves, a held VM
/// image imported with `role: "data"` lands in the data half, which no
/// install lays again; one with no role lands in the system half, as before.
#[tokio::test]
async fn an_import_with_role_data_lands_in_the_data_half() {
    use stormblock::drive::filedev::FileDevice;
    use stormblock::drive::slab::{Slab, SlabFormat, SlabRole};
    use stormblock::placement::topology::StorageTier;

    let dir = TempDir::new().unwrap();
    let mut vm = VolumeManager::new(DEFAULT_EXTENT_SIZE);
    for role in [SlabRole::System, SlabRole::Data] {
        let path = dir.path().join(format!("{role:?}.slab"));
        let dev: Arc<dyn BlockDevice> =
            Arc::new(FileDevice::open_with_capacity(path.to_str().unwrap(), 256 * 1024 * 1024).await.unwrap());
        let fmt = SlabFormat::new(DEFAULT_EXTENT_SIZE, StorageTier::Hot)
            .with_role(role)
            .with_auto_metadata(dev.capacity_bytes());
        vm.add_slab(Slab::format_with(dev, fmt).await.unwrap()).await;
    }
    let mut config = StormBlockConfig::default();
    config.management.data_dir = Some(dir.path().to_str().unwrap().to_string());
    let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
    let state = Arc::new(AppState::new(config, vm, reg, gem));
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    let image = dir.path().join("vm.raw");
    std::fs::write(&image, vec![0x42u8; 8 * 1024 * 1024]).unwrap();

    let import = |name: &'static str, role: Option<&'static str>| {
        let (client, url, image) = (client.clone(), url.clone(), image.clone());
        async move {
            let mut body = serde_json::json!({ "name": name, "file": image.to_str().unwrap(), "verify": false });
            if let Some(r) = role {
                body["role"] = r.into();
            }
            let mut st: serde_json::Value =
                client.post(format!("{url}/api/v1/volumes/import")).json(&body).send().await.unwrap().json().await.unwrap();
            let id = st["id"].as_str().unwrap().to_string();
            for _ in 0..400 {
                if st["state"] == "done" || st["state"] == "failed" {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                st = client.get(format!("{url}/api/v1/volumes/import/{id}")).send().await.unwrap().json().await.unwrap();
            }
            assert_eq!(st["state"], "done", "{st}");
            let vol = st["volume_id"].as_str().unwrap().to_string();
            let v: serde_json::Value =
                client.get(format!("{url}/api/v1/volumes/{vol}")).send().await.unwrap().json().await.unwrap();
            assert_eq!(v["sealed"], true, "{v}");
            let roles: Vec<String> = v["placement"]["slabs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["role"].as_str().unwrap().to_string())
                .collect();
            roles
        }
    };
    assert_eq!(import("media-data", Some("data")).await, vec!["data"], "role data: the data half only");
    assert_eq!(import("media-default", None).await, vec!["system"], "no role: the system half, as before");
    server.abort();
}

/// #326 (stormvm#63): a config drive for openSUSE's combustion is
/// `combustion/script` — a subdirectory — on a filesystem labelled
/// `combustion`, looked up by that exact name. The seed door keeps the
/// directory and, asked to, the label's case; a cloud-init seed with no
/// directories and no `keep_case` is written as it always was.
#[tokio::test]
async fn a_seed_keeps_its_directories_and_asked_to_its_labels_case() {
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let c = reqwest::Client::new();
    let vol = |name: &'static str| {
        let c = c.clone();
        let url = url.clone();
        async move {
            let v: serde_json::Value = c
                .post(format!("{url}/api/v1/volumes"))
                .json(&serde_json::json!({"name": name, "size": "64M"}))
                .send().await.unwrap().json().await.unwrap();
            Uuid::parse_str(v["id"].as_str().unwrap()).unwrap()
        }
    };
    let read = |id: Uuid| {
        let state = state.clone();
        async move {
            let dev: Arc<dyn BlockDevice> = {
                let vm = state.volume_manager.lock().await;
                vm.get_volume(&VolumeId(id)).unwrap()
            };
            stormblock::image::fat::read_tree(dev).await.unwrap()
        }
    };

    // Combustion: the script in its directory, the label lower case.
    let id = vol("vm1-combustion").await;
    let r = c
        .post(format!("{url}/api/v1/volumes/{id}/cidata"))
        .json(&serde_json::json!({
            "label": "combustion",
            "keep_case": true,
            "files": [{"path": "/combustion/script", "contents": "#!/bin/sh\n# combustion: network\necho ok\n"}],
        }))
        .send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(body["label"], "combustion", "{body}");
    assert_eq!(body["written"], serde_json::json!(["combustion/script"]), "{body}");
    let tree = read(id).await;
    assert_eq!(tree.label, "combustion");
    assert!(tree.dirs.iter().any(|d| d == "combustion"), "{:?}", tree.dirs);
    let script = tree.files.iter().find(|(p, _)| p == "combustion/script").expect("combustion/script");
    assert_eq!(script.1, b"#!/bin/sh\n# combustion: network\necho ok\n");
    assert!(!tree.files.iter().any(|(p, _)| p == "script"), "nothing at the root: {:?}", tree.files);
    // The root directory's label entry carries the same bytes as the boot
    // sector's: libblkid reads that one first.
    let dev: Arc<dyn BlockDevice> = {
        let vm = state.volume_manager.lock().await;
        vm.get_volume(&VolumeId(id)).unwrap()
    };
    let mut raw = vec![0u8; 4 << 20];
    dev.read(0, &mut raw).await.unwrap();
    let entry = raw.windows(12).any(|w| &w[..11] == b"combustion " && w[11] == 0x08);
    assert!(entry, "a lower-case volume label entry in the root directory");

    // Cloud-init, as before: upper case, flat.
    let id = vol("vm1-cidata").await;
    let r = c
        .post(format!("{url}/api/v1/volumes/{id}/cidata"))
        .json(&serde_json::json!({
            "files": [
                {"path": "/meta-data", "contents": "instance-id: vm1\n"},
                {"path": "user-data", "contents": "#cloud-config\n"},
            ],
        }))
        .send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    let tree = read(id).await;
    assert_eq!(tree.label, "CIDATA");
    let mut names: Vec<&str> = tree.files.iter().map(|(p, _)| p.as_str()).collect();
    names.sort();
    assert_eq!(names, ["meta-data", "user-data"]);

    // Refused, with nothing written: a label FAT cannot hold, a path that
    // climbs out.
    for body in [
        serde_json::json!({"label": "a-label-too-long", "keep_case": true, "files": [{"path": "/x", "contents": ""}]}),
        serde_json::json!({"files": [{"path": "/../x", "contents": ""}]}),
        serde_json::json!({"files": [{"path": "/", "contents": ""}]}),
    ] {
        let r = c.post(format!("{url}/api/v1/volumes/{id}/cidata")).json(&body).send().await.unwrap();
        assert_eq!(r.status(), 400, "{body}");
    }
    assert_eq!(read(id).await.label, "CIDATA");
    server.abort();
}

/// #571: the kube volume list never holds the volume manager while it waits
/// for another lock. pvetest1 (23.25.0): `GET /apis/storage.storm.io/v1/volumes`
/// held the manager and asked for `v1` (and `ublk_exports`), while a `/v1`
/// handler held `v1` (and `volumes_in_use`, at start, held `ublk_exports`)
/// and asked for the manager: an hour, every `/api/v1/volumes` behind it,
/// no apiserver. Here each of the other locks is held while the list runs;
/// the manager must stay free, and the list answers once the lock is let go.
/// #709 (finding 2e2144771e67): the kube slab list never holds the registry
/// while it waits for the manager. A delete takes the manager, then the
/// registry's write lock; a list that took the registry first and then
/// waited on the manager deadlocked both. Here the manager is held as a
/// delete holds it while the list runs; the registry's write lock must still
/// be had, and the list answers once the manager is let go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_kube_slab_list_waits_on_the_manager_holding_no_registry() {
    use std::time::Duration;
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();
    for path in ["slabs", "slabs?watch=false"] {
        let vm = state.volume_manager.lock().await;
        let list = tokio::spawn({
            let (client, url) = (client.clone(), url.clone());
            async move { client.get(format!("{url}/apis/storage.storm.io/v1/{path}")).send().await.unwrap().json::<serde_json::Value>().await.unwrap() }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        // What the delete does next, holding the manager: the registry's
        // write lock. The list must not hold it.
        let reg = tokio::time::timeout(Duration::from_secs(5), state.slab_registry.write())
            .await
            .unwrap_or_else(|_| panic!("the slab list holds the registry while it waits for the manager (#709)"));
        drop(reg);
        drop(vm);
        let slabs = tokio::time::timeout(Duration::from_secs(10), list).await.expect("the list answers once let go").unwrap();
        assert!(slabs["items"].as_array().is_some_and(|a| !a.is_empty()), "{path}: {slabs}");
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_kube_volume_list_holds_the_manager_while_waiting_for_nothing() {
    use std::time::Duration;
    let dir = TempDir::new().unwrap();
    let state = setup(&dir).await;
    state.volume_manager.lock().await.create_volume_any("vol-571", 64 << 20).await.unwrap();
    let (url, server) = start(state.clone()).await;
    let client = reqwest::Client::new();

    for which in ["v1", "ublk_exports"] {
        // The other lock, as a `/v1` handler (or the start's in-use check)
        // holds it before it asks for the manager.
        let v1_guard = (which == "v1").then(|| state.v1.try_lock().expect("v1 free"));
        let ublk_guard = (which == "ublk_exports").then(|| state.ublk_exports.try_lock().expect("ublk_exports free"));
        let list = tokio::spawn({
            let (client, url) = (client.clone(), url.clone());
            async move {
                client.get(format!("{url}/apis/storage.storm.io/v1/volumes")).send().await.unwrap().json::<serde_json::Value>().await.unwrap()
            }
        });
        // Let the list reach whatever it waits on.
        tokio::time::sleep(Duration::from_millis(300)).await;
        // What the holder does next: the manager. It must not be held.
        let vm = tokio::time::timeout(Duration::from_secs(5), state.volume_manager.lock())
            .await
            .unwrap_or_else(|_| panic!("the volume manager is held by the kube list while it waits for {which} (#571)"));
        drop(vm);
        drop(v1_guard);
        drop(ublk_guard);
        let vols = tokio::time::timeout(Duration::from_secs(10), list).await.expect("the list answers once let go").unwrap();
        assert!(
            vols["items"].as_array().unwrap().iter().any(|v| v["spec"]["name"] == "vol-571"),
            "{which}: {vols}"
        );
    }
    // The other half: the in-use check (run at start, #141) waiting on the
    // manager holds no `ublk_exports` meanwhile.
    let vm = state.volume_manager.lock().await;
    let in_use = tokio::spawn({
        let state = state.clone();
        async move { stormblock::mgmt::api::volumes_in_use(&state).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(state.ublk_exports.try_lock().is_ok(), "volumes_in_use holds ublk_exports while it waits on the manager (#571)");
    drop(vm);
    tokio::time::timeout(Duration::from_secs(10), in_use).await.expect("the in-use check answers").unwrap();
    server.abort();
}

/// #665 (server8 12.92, `cilium-operator`): a sealed golden whose record says
/// ext4 and whose first blocks hold no ext4 superblock. The first clone is
/// refused and rolled back, the golden is marked with why, and every later
/// clone is refused at once with that reason.
#[tokio::test]
async fn a_golden_whose_content_is_not_its_record_is_not_served() {
    use stormblock::fs::template::{broken_goldens, clone_volume, CloneSpec, TemplateError};
    let dir = TempDir::new().unwrap();
    let devices = common::create_file_devices(&dir, 1, 1 << 30).await;
    let mut vm = VolumeManager::new(DEFAULT_EXTENT_SIZE);
    vm.add_backing_device(stormblock::raid::RaidArrayId(Uuid::new_v4()), devices[0].clone()).await;
    let g = vm.create_volume_any("cilium-operator.golden", 16 * DEFAULT_EXTENT_SIZE).await.unwrap();
    // Written, but not an ext4: its record says one.
    vm.get_volume_handle(&g).unwrap().write(0, &vec![0u8; 8192]).await.unwrap();
    vm.set_fs_info(
        g,
        Some(stormblock::volume::FsInfo {
            kind: "ext4".into(),
            journal: true,
            features: None,
            sixty_four_bit: true,
            metadata_csum: true,
            csum_seed: true,
            label: String::new(),
            uuid: Some(Uuid::new_v4()),
        }),
    )
    .await
    .unwrap();
    vm.seal_volume(g, None).await.unwrap();
    let vm = Arc::new(stormblock::lockwatch::TrackedMutex::new(vm));

    match clone_volume(&vm, g, &CloneSpec::new("ctr-ct-a")).await {
        Err(TemplateError::Internal(why)) => assert!(why.contains("discarded"), "the failed clone rolled back: {why}"),
        Err(e) => panic!("refused otherwise: {e}"),
        Ok(_) => panic!("a clone of a golden with no filesystem"),
    }
    let marked = broken_goldens();
    assert!(marked.iter().any(|(id, why)| *id == g && why.contains("ext4") && why.contains("#665")), "{marked:?}");

    match clone_volume(&vm, g, &CloneSpec::new("ctr-ct-b")).await {
        Err(TemplateError::Conflict(why)) => assert!(why.contains("cilium-operator.golden") && why.contains("#665"), "{why}"),
        Err(e) => panic!("refused, but not as a conflict: {e}"),
        Ok(_) => panic!("a clone of a golden known broken"),
    }
    // Set aside (#665): its name is free for a good copy, the broken one kept
    // under `<name>-broken-<unix>` and still refused.
    let named = |n: &'static str| {
        let vm = vm.clone();
        async move { vm.lock().await.find_volume(n).await }
    };
    assert_eq!(named("cilium-operator.golden").await, None, "the name is free");
    let aside = vm.lock().await.get_volume_handle(&g).unwrap().name().await;
    assert!(aside.starts_with("cilium-operator.golden-broken-"), "{aside}");
    assert!(stormblock::fs::template::is_broken_golden(&g));
    let marked = broken_goldens();
    assert!(marked.iter().any(|(id, why)| *id == g && why.contains(&format!("set aside as {aside}"))), "{marked:?}");
    // A good copy takes the name.
    let fresh = vm.lock().await.create_volume_any("cilium-operator.golden", DEFAULT_EXTENT_SIZE).await;
    assert!(fresh.is_ok(), "{fresh:?}");
}
