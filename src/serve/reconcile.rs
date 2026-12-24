//! The export reconciler — declared intent in, live targets out.
//!
//! The engine's `/api/v1/exports` records intent and stops there; wiring it
//! into a target is this profile's job. What the reconciler guarantees:
//!
//! * **Stable identity** (issue #1). A LUN id is allocated once, persisted in
//!   `wiring.json`, honoured on every later boot, and never reused. An
//!   initiator's disk cannot silently change which volume it points at.
//! * **Reachable addressing** (issue #2). Every export gets its own dedicated
//!   target on its own port: for NVMe — the default transport — its own
//!   **subsystem NQN with the volume as namespace 1**; for a legacy iSCSI
//!   export, a target IQN with the volume at LUN 0. RouterOS attaches one
//!   namespace per `/disk add` and a host connecting to a shared subsystem
//!   would discover every namespace on it, so one target per volume is what
//!   makes "attach this volume" expressible in either transport.
//! * **No wiring for a transport that is not served.** An iSCSI row while
//!   `[serve] iscsi_enabled` is off is reported blocked and left alone —
//!   never half-wired, never silently converted to NVMe (its initiator is
//!   looking for an IQN, not an NQN).
//! * **Ordered teardown** (issue #7). A withdrawn export goes
//!   `active → draining → withdrawn`: the LUN stays wired until the initiator
//!   has disconnected or the grace period expires, and only then is an
//!   ephemeral clone garbage-collected.

use std::collections::{HashMap, HashSet};

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use uuid::Uuid;

#[cfg(feature = "iscsi")]
use crate::mgmt::api::luns;
use crate::mgmt::{ExportEntry, ExportProtocol, ExportStatus};
#[cfg(feature = "iscsi")]
use crate::mgmt::LunBacking;
#[cfg(feature = "iscsi")]
use crate::target::iscsi::{IscsiConfig, IscsiTarget};
use crate::target::nvmeof::{NvmeofConfig, NvmeofTarget};
use crate::volume::VolumeId;

use super::ctx::ServeContext;
#[cfg(feature = "iscsi")]
use super::ctx::Portal;
use super::ctx::Subsystem;
use super::netstat;
use super::wiring::{WireProto, WireState, Wiring};

/// Run the reconciler until the process exits.
pub async fn run(ctx: Arc<ServeContext>) {
    let interval = Duration::from_secs(ctx.cfg.reconcile_secs);
    loop {
        if let Err(e) = pass(&ctx).await {
            ctx.status.bump(&ctx.status.reconciler_errors);
            tracing::warn!("reconciler pass failed: {e}");
        }
        ctx.status.set(&ctx.status.reconciled, true);
        tokio::time::sleep(interval).await;
    }
}

/// One full reconcile. Safe to call repeatedly; every step is idempotent.
pub async fn pass(ctx: &Arc<ServeContext>) -> anyhow::Result<()> {
    let mut dirty = false;
    let mut newly_active: Vec<Uuid> = Vec::new();

    // ── 1. Reconcile the row set against the export table ─────────────────
    // The export table is read *inside* the wiring lock, and every writer
    // that adds an export takes that same lock across both mutations. Read
    // outside it and a pass that snapshotted the table a moment before an
    // export was declared would see the fresh row as an orphan and start
    // draining a LUN that had only just been created.
    {
        let mut w = ctx.wiring.lock().await;
        // Only `/serve/v1`'s own exports (#217). The engine's — a host-bound
        // export on the host's own subsystem (#210), a shared-subsystem
        // export, an iSCSI LUN — are served by the engine under its own host
        // policy; wiring one here put it on a portal that admits any host,
        // and rewrote its NSID to 1. An entry from before the mark is
        // recognised by serve's per-volume name and marked now.
        let entries: Vec<ExportEntry> = {
            let mut ex = ctx.state.exports.write().await;
            let mut ours = Vec::new();
            for e in ex.iter_mut() {
                if super::wiring::serve_owned(e, &ctx.cfg.nqn_prefix, &ctx.cfg.iqn_prefix) {
                    if !e.serve {
                        e.serve = true;
                        dirty = true;
                    }
                    ours.push(e.clone());
                }
            }
            ours
        };
        // A row for an export that is not serve's — one an earlier engine
        // wired — is no longer live: it drains like a withdrawn export, its
        // portal closes, and the export itself stays with the engine.
        let live: HashSet<Uuid> = entries.iter().map(|e| e.id).collect();

        // 1a. Exports we have not seen before get their identity pinned.
        for e in entries.iter() {
            if w.get(&e.id).is_some() {
                continue;
            }
            let proto = match e.protocol {
                ExportProtocol::Nvmeof => WireProto::Nvmeof,
                ExportProtocol::Iscsi => WireProto::Iscsi,
            };
            match w.insert(
                e.id,
                e.volume_id,
                proto,
                e.lun_id,
                &ctx.cfg.iqn_prefix,
                &ctx.cfg.nqn_prefix,
                ctx.cfg.portal_base,
                ctx.cfg.portal_span,
                false,
            ) {
                Ok(row) => {
                    dirty = true;
                    match row.protocol {
                        WireProto::Nvmeof => tracing::info!(
                            "export {} volume {} -> nvme subsystem {} on port {}",
                            row.export_id,
                            row.volume_id,
                            row.nqn.as_deref().unwrap_or("?"),
                            row.portal_port
                        ),
                        WireProto::Iscsi => tracing::info!(
                            "export {} volume {} -> LUN {:?} (portal {}, iqn {})",
                            row.export_id, row.volume_id, row.lun, row.portal_port, row.iqn
                        ),
                    }
                }
                Err(err) => {
                    ctx.status.bump(&ctx.status.reconciler_errors);
                    tracing::error!("export {}: cannot allocate wiring: {err}", e.id);
                }
            }
        }

        // 1b. Exports that disappeared start draining.
        let grace = Duration::from_secs(ctx.cfg.drain_grace_secs);
        let mut deadlines = ctx.drain_deadlines.lock().await;
        for row in w.exports.iter_mut() {
            let gone = !live.contains(&row.export_id);
            match row.state {
                WireState::Active | WireState::Pending if gone => {
                    row.state = WireState::Draining;
                    deadlines.insert(row.export_id, Instant::now() + grace);
                    dirty = true;
                    tracing::info!(
                        "export {} withdrawn — draining {} (grace {}s)",
                        row.export_id,
                        match row.protocol {
                            WireProto::Nvmeof => format!("nqn {}", row.nqn.as_deref().unwrap_or("?")),
                            WireProto::Iscsi => format!("LUN {:?}", row.lun),
                        },
                        ctx.cfg.drain_grace_secs
                    );
                }
                // Restarted mid-drain: restart the clock rather than pull the
                // LUN out from under whoever is still attached.
                WireState::Draining => {
                    deadlines.entry(row.export_id).or_insert_with(|| Instant::now() + grace);
                }
                _ => {}
            }
        }
    }

    // ── 2. Wire pending rows ──────────────────────────────────────────────
    let orphan_grace = Duration::from_secs(ctx.cfg.orphan_export_grace_secs);
    // Snapshot the rows to wire so the volume-manager lock is never taken
    // while the wiring lock is held.
    let pending: Vec<Wiring> = {
        let w = ctx.wiring.lock().await;
        w.exports.iter().filter(|r| r.state == WireState::Pending).cloned().collect()
    };
    for row in pending {
        // A transport that is not being served can never wire this row. Say so
        // once — on every pass would be 30 identical lines a minute — and move
        // on; `refresh_counters` keeps it out of `exports_pending` so it does
        // not wedge readiness for the exports that ARE wireable.
        if ctx.is_blocked(&row) {
            if ctx.blocked_reported.lock().await.insert(row.export_id) {
                // Which transport is missing decides what the operator can do
                // about it, so the two cases do not share a sentence.
                match row.protocol {
                    WireProto::Iscsi => tracing::warn!(
                        "export {} (volume {}) is iSCSI, but iSCSI is not served — left unwired. \
                         Set `[serve] iscsi_enabled = true` to bring the legacy stack up, or \
                         withdraw the export and recreate it with protocol \"nvme-tcp\"",
                        row.export_id,
                        row.volume_id
                    ),
                    WireProto::Nvmeof => tracing::warn!(
                        "export {} (volume {}) is NVMe-TCP, but this build has no NVMe-oF \
                         support — left unwired. Withdraw the export and recreate it with \
                         protocol \"iscsi\", or run a build with the nvmeof feature",
                        row.export_id,
                        row.volume_id
                    ),
                }
            }
            continue;
        }

        let dev = { ctx.state.volume_manager.lock().await.get_volume(&VolumeId(row.volume_id)) };
        let Some(dev) = dev else {
            // A volume that has not been created yet is normal right after a
            // POST. A volume that never appears is not: the row can never be
            // wired, nothing else removes it, and `Pending` gates readiness —
            // so mk retried it forever and reported `ready=false` for good
            // (#15, found with 26 such rows on rose1).
            //
            // Time it rather than acting on the first miss, because the
            // legitimate case looks identical for a moment. Past the grace,
            // withdraw the export entry: that hands the row to the ordered
            // teardown in step 1b instead of deleting it here, which keeps
            // one path responsible for pulling wiring apart.
            if orphan_grace.is_zero() {
                tracing::debug!(
                    "export {}: volume {} not present yet",
                    row.export_id,
                    row.volume_id
                );
                continue;
            }
            let first = {
                let mut seen = ctx.export_orphan_first_seen.lock().await;
                *seen.entry(row.export_id).or_insert_with(Instant::now)
            };
            if first.elapsed() < orphan_grace {
                tracing::debug!(
                    "export {}: volume {} not present yet",
                    row.export_id,
                    row.volume_id
                );
                continue;
            }
            let withdrawn = ctx.withdraw_exports_for_volume(row.volume_id).await;
            if withdrawn.is_empty() {
                // No entry to withdraw, so the row is already detached from
                // the export table and step 1b will drain it on its own.
                tracing::debug!(
                    "export {}: volume {} absent and no export entry to withdraw",
                    row.export_id,
                    row.volume_id
                );
            } else {
                if let Err(e) = ctx.persist_exports().await {
                    ctx.status.bump(&ctx.status.reconciler_errors);
                    tracing::error!("persisting export table after withdrawing {withdrawn:?}: {e}");
                    continue;
                }
                tracing::warn!(
                    "export {} names volume {}, which has not existed for {}s — withdrawing {:?}.                      A volume was deleted without its export; the row would otherwise stay pending                      forever and hold readiness down (#15)",
                    row.export_id,
                    row.volume_id,
                    orphan_grace.as_secs(),
                    withdrawn
                );
            }
            ctx.export_orphan_first_seen.lock().await.remove(&row.export_id);
            continue;
        };
        // It wired, so it was never an orphan — forget any timing for it.
        ctx.export_orphan_first_seen.lock().await.remove(&row.export_id);

        // NVMe rows get a dedicated subsystem and nothing else: there is no
        // shared-target LUN to pin, and the volume is namespace 1 of its own
        // subsystem.
        if row.protocol == WireProto::Nvmeof {
            match start_subsystem(ctx, &row, dev).await {
                Ok(()) => {
                    // The serve listener's port (#188): a row from before has a
                    // port of its own, which nothing listens on any more.
                    let port = ctx.nvme_listener.lock().await.as_ref().map(|l| l.port).unwrap_or(row.portal_port);
                    let mut row = row.clone();
                    row.portal_port = port;
                    let mut w = ctx.wiring.lock().await;
                    if let Some(r) = w.get_mut(&row.export_id) {
                        r.state = WireState::Active;
                        r.portal_port = port;
                    }
                    drop(w);
                    // Record the NSID where a consumer can see it, the way
                    // `ensure_lun` records the LUN id. It is always 1: the
                    // volume is the only namespace of its own subsystem, and
                    // an entry restored with anything else was written by the
                    // old shared-subsystem scheme.
                    {
                        let mut ex = ctx.state.exports.write().await;
                        if let Some(e) = ex.iter_mut().find(|e| e.id == row.export_id) {
                            if e.nsid != Some(1) {
                                e.nsid = Some(1);
                            }
                        }
                    }
                    // And where it is served, so a claim can hand out the
                    // address that names the volume rather than a namespace
                    // number in a shared subsystem (#98). This is the only
                    // place the port is known — the wiring assigns it.
                    {
                        let mut p = ctx.state.nvme_portals.write().await;
                        p.insert(
                            row.volume_id,
                            (
                                row.nqn.clone().unwrap_or_default(),
                                row.portal_port,
                            ),
                        );
                    }
                    dirty = true;
                    newly_active.push(row.export_id);
                    tracing::info!(
                        "export {} volume {} -> nvme ACTIVE ({}:{} nqn {} nsid 1)",
                        row.export_id,
                        row.volume_id,
                        ctx.cfg.advertise_addr,
                        row.portal_port,
                        row.nqn.as_deref().unwrap_or("?"),
                    );
                }
                Err(e) => {
                    ctx.status.bump(&ctx.status.reconciler_errors);
                    tracing::error!(
                        "export {}: nvme subsystem on port {} failed: {e}",
                        row.export_id, row.portal_port
                    );
                }
            }
            continue;
        }

        // An iSCSI row in a build with no iSCSI never gets here — `is_blocked`
        // sent it to `continue` above — but the binding still has to be used.
        #[cfg(not(feature = "iscsi"))]
        let _ = dev;

        // Shared multi-LUN target, at the volume's pinned LUN id. This goes
        // through the engine's LUN table rather than straight to
        // `add_lun_dynamic`, so the table, `luns.json` and the target all
        // agree — the engine restores from that file at boot and allocates
        // fresh ids out of it, and a LUN it does not know about would be
        // handed to somebody else.
        #[cfg(feature = "iscsi")]
        if let Err(e) = ensure_lun(ctx, &row).await {
            ctx.status.bump(&ctx.status.reconciler_errors);
            tracing::error!("export {}: attaching LUN {:?}: {e}", row.export_id, row.lun);
            continue;
        }

        // Dedicated single-volume target.
        #[cfg(feature = "iscsi")]
        match start_portal(ctx, &row, dev).await {
            Ok(()) => {
                let mut w = ctx.wiring.lock().await;
                if let Some(r) = w.get_mut(&row.export_id) {
                    r.state = WireState::Active;
                }
                drop(w);
                dirty = true;
                newly_active.push(row.export_id);
                tracing::info!(
                    "export {} volume {} -> LUN {:?} ACTIVE (portal {}:{} iqn {})",
                    row.export_id,
                    row.volume_id,
                    row.lun,
                    ctx.cfg.advertise_addr,
                    row.portal_port,
                    row.iqn
                );
            }
            Err(e) => {
                if let Some(lun) = row.lun {
                    luns::detach_lun(&ctx.state, lun).await;
                }
                ctx.status.bump(&ctx.status.reconciler_errors);
                tracing::error!("export {}: portal {} failed: {e}", row.export_id, row.portal_port);
            }
        }
    }

    // ── 3. Finish draining once nobody is attached (or grace expires) ─────
    let draining: Vec<Wiring> = {
        let w = ctx.wiring.lock().await;
        w.exports.iter().filter(|r| r.state == WireState::Draining).cloned().collect()
    };
    for row in draining {
        let expired = {
            let deadlines = ctx.drain_deadlines.lock().await;
            deadlines.get(&row.export_id).map(|d| Instant::now() >= *d).unwrap_or(true)
        };
        // Ask the target how many connections it is serving.
        //
        // The target is the only thing that knows. Everything else infers, and
        // this used to infer from /proc/net/tcp — a *sample* of a fact this
        // process owns exactly, and a sample taken while an initiator is
        // connecting does not contain it. That is how an export was released
        // 26 ms after two controllers attached, taking the volume with it and
        // hanging a consumer that was mid-write.
        //
        // Draining stops the target accepting first, and that is the part that
        // matters: with the listener closed nothing new can attach, so a count
        // of zero means *finished* rather than *not started yet*. No timing,
        // no second look, no window to lose. The grace remains as the bound on
        // an initiator that never lets go.
        let live = match row.protocol {
            WireProto::Nvmeof => {
                let mut subs = ctx.subsystems.lock().await;
                let shared = held_by_another(&subs, &row.export_id);
                let live = match subs.get_mut(&row.export_id) {
                    // Another export of the volume serves its subsystem now
                    // (#818): this one lets go at once and the subsystem
                    // stays open, admitting that export's hosts. Closing it
                    // here refused the new export's first Connect.
                    Some(s) if shared => {
                        s.draining = true;
                        Some(0)
                    }
                    // The subsystem, not the listener others share (#188):
                    // it takes no new Connect, so 0 means finished.
                    Some(s) => {
                        s.draining = true;
                        s.sub.stop_accepting();
                        Some(s.sub.live_connections())
                    }
                    // Nothing is attached to a target that no longer exists.
                    None => Some(0),
                };
                if shared {
                    if let Some(me) = subs.get(&row.export_id) {
                        if let Some(a) = live_access(&subs, &me.nqn) {
                            me.sub.set_access(a);
                        }
                    }
                }
                live
            }
            // iSCSI keeps the old inference for now: its target has a session
            // registry of its own, and the same fix belongs there rather than
            // in a second reading of /proc.
            _ => netstat::established_on_port(row.portal_port),
        };
        let withdraw = match live {
            Some(0) => true,
            Some(n) if expired => {
                tracing::warn!(
                    "export {}: grace expired with {n} session(s) still attached on port {} — withdrawing anyway",
                    row.export_id,
                    row.portal_port
                );
                true
            }
            Some(n) => {
                tracing::debug!("export {}: {n} session(s) still attached, waiting", row.export_id);
                false
            }
            // Unknown is not idle, so only the timeout may release it.
            None => expired,
        };
        if !withdraw {
            continue;
        }

        if row.protocol == WireProto::Nvmeof {
            stop_subsystem(ctx, &row.export_id).await;
        } else {
            #[cfg(feature = "iscsi")]
            {
                stop_portal(ctx, &row.export_id).await;
                if let Some(lun) = row.lun {
                    luns::detach_lun(&ctx.state, lun).await;
                }
            }
        }
        let mut w = ctx.wiring.lock().await;
        if let Some(r) = w.get_mut(&row.export_id) {
            r.state = WireState::Withdrawn;
        }
        drop(w);
        ctx.drain_deadlines.lock().await.remove(&row.export_id);
        // Stop advertising it. An address that outlives what it names is how
        // a consumer attaches someone else's volume (#96, #98). Unless another
        // export of the volume serves the same subsystem (#818): the address
        // is still true, and it is that export's.
        let still_served = match row.nqn.as_deref() {
            Some(nqn) => ctx.subsystems.lock().await.values().any(|s| s.nqn == nqn),
            None => false,
        };
        if !still_served {
            ctx.state.nvme_portals.write().await.remove(&row.volume_id);
        }
        dirty = true;
        tracing::info!(
            "export {} withdrawn — {} released, port {} closed",
            row.export_id,
            match row.protocol {
                WireProto::Nvmeof => format!("nqn {}", row.nqn.as_deref().unwrap_or("?")),
                WireProto::Iscsi => format!("LUN {:?}", row.lun),
            },
            row.portal_port
        );
    }

    // ── 4. GC: drop withdrawn rows, delete the volumes marked ephemeral ───
    let withdrawn: Vec<Wiring> = {
        let w = ctx.wiring.lock().await;
        w.exports.iter().filter(|r| r.state == WireState::Withdrawn).cloned().collect()
    };
    for row in withdrawn {
        if row.ephemeral {
            // Read its table entries first and persist after the manager is
            // let go (#475): the reconciler is no API request, so a persist
            // inside the delete flushed every slab with the manager held
            // (10.5 s on server1's SMR disk, every clone queued behind it).
            let id = VolumeId(row.volume_id);
            let pre = crate::volume::VolumeManager::preread_unlocked(&ctx.state.volume_manager, id).await.ok();
            let mut vm = ctx.state.volume_manager.lock().await;
            let defer = vm.defer_persists();
            let res = vm.delete_volume_preread(id, None, pre).await.map(|_| ());
            let owed = defer.owed();
            drop(vm);
            if owed {
                crate::volume::VolumeManager::persist_detached(&ctx.state.volume_manager).await;
            }
            match res {
                Ok(()) => {
                    ctx.state.eraser.kick();
                    ctx.status.bump(&ctx.status.volumes_gc);
                    tracing::info!("gc: ephemeral volume {} deleted", row.volume_id);
                }
                // Withdrawn from the network, but the node itself still has
                // it as a device (#267: an image clone attached over ublk and
                // mounted under running containers, whose portal never saw a
                // session). The row stays, withdrawn, and a later pass
                // deletes the volume once it is detached — dropping the row
                // here would leak it, deleting it took the containers' files.
                Err(crate::volume::thin::VolumeError::InUse { by, .. }) => {
                    if ctx.blocked_reported.lock().await.insert(row.export_id) {
                        tracing::warn!(
                            "gc: ephemeral volume {} of withdrawn export {} is still in use by {} — \
                             kept until it is detached",
                            row.volume_id,
                            row.export_id,
                            by.join(", ")
                        );
                    }
                    continue;
                }
                // Gone already (#679): sealed into a template, or deleted by
                // its owner through the API. The delete has nothing left to
                // do, and the row goes below.
                Err(crate::volume::thin::VolumeError::VolumeNotFound(_)) => {
                    tracing::debug!("gc: ephemeral volume {} was already gone; its export record is dropped", row.volume_id)
                }
                Err(e) => tracing::warn!("gc: deleting volume {}: {e}", row.volume_id),
            }
        }
        ctx.wiring.lock().await.remove(&row.export_id);
        if let Some(h) = &row.host_nqn {
            crate::mgmt::nvme_hosts::release_export(&ctx.state, h, row.export_id).await;
        }
        ctx.blocked_reported.lock().await.remove(&row.export_id);
        dirty = true;
    }

    // ── 5. Reflect wiring back into the engine's export table ─────────────
    if !newly_active.is_empty() {
        let mut ex = ctx.state.exports.write().await;
        for e in ex.iter_mut() {
            if newly_active.contains(&e.id) {
                e.status = ExportStatus::Active;
            }
        }
    }

    // ── 6. Persist and publish ────────────────────────────────────────────
    if dirty {
        ctx.wiring.lock().await.persist()?;
        ctx.persist_exports().await?;
    }
    refresh_counters(ctx).await;
    Ok(())
}

/// Make sure the volume is present at `row.lun` on the shared target, and
/// that the export entry records the id.
///
/// Idempotent by design: at boot the engine's `restore_luns` has usually
/// re-attached the LUN from `luns.json` already, and an export created
/// through `POST /api/v1/exports` was wired by the engine on the way in. Only
/// the gaps — an export mk declared itself, or one whose LUN went missing —
/// need an attach.
#[cfg(feature = "iscsi")]
async fn ensure_lun(ctx: &Arc<ServeContext>, row: &Wiring) -> anyhow::Result<()> {
    let Some(lun) = row.lun else {
        return Err(anyhow::anyhow!("iscsi wiring row has no LUN id"));
    };
    let already = ctx.state.lun_entries.read().await.contains_key(&lun);
    if !already {
        luns::attach_lun(
            &ctx.state,
            LunBacking::Volume { volume_id: row.volume_id },
            Some(lun),
            false,
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    }

    // Record the id where a consumer can see it. The engine fills this in for
    // exports created through its own API; mk-declared ones start as None.
    let mut ex = ctx.state.exports.write().await;
    if let Some(e) = ex.iter_mut().find(|e| e.id == row.export_id) {
        if e.lun_id != Some(lun) {
            e.lun_id = Some(lun);
        }
    }
    Ok(())
}

/// Bind and run a dedicated single-volume iSCSI target for one export.
///
/// The listener is bound here rather than inside `IscsiTarget::run` so a port
/// clash surfaces as an error on this export instead of a task that dies
/// silently.
#[cfg(feature = "iscsi")]
async fn start_portal(
    ctx: &Arc<ServeContext>,
    row: &Wiring,
    dev: Arc<dyn crate::drive::BlockDevice>,
) -> anyhow::Result<()> {
    let mut portals = ctx.portals.lock().await;
    if portals.contains_key(&row.export_id) {
        return Ok(());
    }

    let addr = SocketAddr::new(ctx.portal_bind_ip(), row.portal_port);
    let listener = crate::netif::bind_data_listener(addr)
        .await
        .map_err(|e| anyhow::anyhow!("binding {addr}: {e}"))?;

    let target = Arc::new(IscsiTarget::new(IscsiConfig {
        listen_addr: addr,
        target_name: row.iqn.clone(),
        chap: None,
        max_sessions: 8,
        // Anything added to IscsiConfig later takes its default rather
        // than breaking the build here.
        ..Default::default()
    }));
    // LUN 0: the only LUN this target will ever have.
    target.add_lun_dynamic(0, dev, false).await;

    let runner = target.clone();
    let iqn = row.iqn.clone();
    let reactor = ctx.reactor.clone();
    let task = tokio::spawn(async move {
        if let Err(e) = runner.run_with_listener(listener, &reactor).await {
            tracing::error!("portal {addr} ({iqn}) stopped: {e}");
        }
    });

    portals.insert(
        row.export_id,
        Portal { target, task, port: row.portal_port, iqn: row.iqn.clone() },
    );
    Ok(())
}

/// Stop an export's dedicated target and release its port.
#[cfg(feature = "iscsi")]
async fn stop_portal(ctx: &Arc<ServeContext>, export_id: &Uuid) {
    if let Some(p) = ctx.portals.lock().await.remove(export_id) {
        p.target.remove_lun(0).await;
        // Aborting the accept loop drops the listener, which frees the port.
        p.task.abort();
        tracing::debug!("portal {} ({}) stopped", p.port, p.iqn);
    }
}

/// The one serve NVMe/TCP listener every export is a subsystem of (#188),
/// bound at `[serve] portal_base` the first time an export needs it. Its own
/// (default) subsystem admits nobody: only an export's NQN is reachable on it.
pub(crate) async fn nvme_listener(ctx: &Arc<ServeContext>) -> anyhow::Result<(Arc<NvmeofTarget>, u16)> {
    let mut l = ctx.nvme_listener.lock().await;
    if let Some(x) = l.as_ref() {
        return Ok((x.target.clone(), x.port));
    }
    let port = ctx.cfg.portal_base;
    let addr = SocketAddr::new(ctx.portal_bind_ip(), port);
    let listener = crate::netif::bind_data_listener(addr)
        .await
        .map_err(|e| anyhow::anyhow!("binding the serve NVMe listener {addr}: {e}"))?;
    let target = Arc::new(NvmeofTarget::new(NvmeofConfig {
        listen_addr: addr,
        nqn: format!("{}:serve", ctx.cfg.nqn_prefix),
        advertised_addr: crate::target::nvmeof::advertise_at(&ctx.cfg.advertise_addr, port),
        ..Default::default()
    }));
    target.default_subsystem().set_access(crate::target::nvmeof::HostAccess::none());
    // A host proves itself here as on the node's other listener (#822).
    crate::mgmt::nvme_creds::apply_rules(&ctx.state);
    target.set_credentials(ctx.state.nvme_creds.live().clone());
    // Every other storage NIC's address (#90).
    target
        .serve_other_listeners(ctx.reactor.clone())
        .await
        .map_err(|e| anyhow::anyhow!("binding the serve NVMe listener's other addresses: {e}"))?;
    let runner = target.clone();
    let reactor = ctx.reactor.clone();
    let task = tokio::spawn(async move {
        if let Err(e) = runner.run_with_listener(listener, &reactor).await {
            tracing::error!("serve NVMe listener {addr} stopped: {e}");
        }
    });
    tracing::info!("/serve/v1: NVMe/TCP exports on {addr}, one subsystem each (#188)");
    *l = Some(crate::serve::ctx::NvmeListener { target: target.clone(), task, port });
    Ok((target, port))
}

/// Serve one export as a subsystem of the serve listener (#188): one NQN per
/// volume, the volume as namespace 1, the export's host access (#212).
async fn start_subsystem(
    ctx: &Arc<ServeContext>,
    row: &Wiring,
    dev: Arc<dyn crate::drive::BlockDevice>,
) -> anyhow::Result<()> {
    let mut subs = ctx.subsystems.lock().await;
    if subs.contains_key(&row.export_id) {
        return Ok(());
    }
    let nqn = row
        .nqn
        .clone()
        .ok_or_else(|| anyhow::anyhow!("nvme wiring row has no NQN"))?;
    let (target, port) = nvme_listener(ctx).await?;
    // Who may connect (#212): the export's host, or any host where the node
    // still allows it, or none. Set before the namespace is there, so there
    // is no moment it admits anyone it should not.
    let access = match &row.host_nqn {
        Some(h) => crate::target::nvmeof::HostAccess::Hosts([(h.clone(), None)].into_iter().collect()),
        None if ctx.cfg.allow_any_host => crate::target::nvmeof::HostAccess::Any,
        None => crate::target::nvmeof::HostAccess::none(),
    };
    // Every export of a volume is the one subsystem its NQN names (#818):
    // it admits the hosts of each export that is not being withdrawn, and an
    // earlier export's drain, which stopped it taking Connects, is over —
    // this export serves it from the moment it is active.
    let admitted = live_access(&subs, &nqn).map(|a| a.union(&access)).unwrap_or_else(|| access.clone());
    let held = subs.values().any(|s| s.nqn == nqn);
    let sub = target.ensure_subsystem(&nqn, admitted.clone());
    sub.set_access(admitted);
    sub.resume_accepting();
    // Namespace 1: the only namespace this subsystem will ever have.
    if !sub.add_namespace_at(1, dev.clone(), false).await && !sub.serves(dev.id().uuid).await {
        if !held {
            target.remove_subsystem(&nqn);
        }
        anyhow::bail!("{nqn}: namespace 1 is another volume's");
    }
    subs.insert(row.export_id, Subsystem { sub, port, nqn, access, draining: false });
    Ok(())
}

/// Whether an export other than `id` that is not being withdrawn holds the
/// subsystem `id` holds (#818).
fn held_by_another(subs: &HashMap<Uuid, Subsystem>, id: &Uuid) -> bool {
    let Some(me) = subs.get(id) else { return false };
    subs.iter().any(|(k, s)| k != id && s.nqn == me.nqn && !s.draining)
}

/// The hosts the exports holding `nqn` that are not being withdrawn admit,
/// together; `None` when there is no such export.
fn live_access(subs: &HashMap<Uuid, Subsystem>, nqn: &str) -> Option<crate::target::nvmeof::HostAccess> {
    subs.values()
        .filter(|s| s.nqn == nqn && !s.draining)
        .map(|s| s.access.clone())
        .reduce(|a, b| a.union(&b))
}

/// Withdraw an export's subsystem: its namespace first (a removal waits for
/// what is in flight, #83), then the subsystem.
async fn stop_subsystem(ctx: &Arc<ServeContext>, export_id: &Uuid) {
    let mut subs = ctx.subsystems.lock().await;
    if let Some(s) = subs.remove(export_id) {
        // Another export of the volume still holds it (#818): its namespace
        // and its NQN are that export's now. Removing them here took a
        // subsystem away a moment after a new export had been answered with
        // it, and that export's host found "unknown subsystem".
        if subs.values().any(|o| o.nqn == s.nqn) {
            tracing::debug!("nvme subsystem {} kept: another export of the volume holds it", s.nqn);
            return;
        }
        s.sub.remove_namespace(1).await;
        if let Some(l) = ctx.nvme_listener.lock().await.as_ref() {
            l.target.remove_subsystem(&s.nqn);
        }
        tracing::debug!("nvme subsystem {} on {} withdrawn", s.nqn, s.port);
    }
}

/// Refresh the readiness counters and the Prometheus gauges.
pub async fn refresh_counters(ctx: &Arc<ServeContext>) {
    let (volumes, virt, alloc, ids) = {
        let table = crate::mgmt::api::volumes::published_rows(&ctx.state).await;
        let rows = table.as_ref().map(|t| t.rows.as_slice()).unwrap_or_default();
        let virt: u64 = rows.iter().filter_map(|r| r["virtual_size_bytes"].as_u64()).sum();
        let alloc: u64 = rows.iter().filter_map(|r| r["allocated_bytes"].as_u64()).sum();
        let ids: HashSet<Uuid> = rows.iter().filter_map(|r| r["id"].as_str()?.parse().ok()).collect();
        (rows.len() as u64, virt, alloc, ids)
    };
    let w = ctx.wiring.lock().await;
    let s = &ctx.status;
    // A row whose transport is not served is blocked, not pending: it is not
    // waiting on anything mk is doing, so it must not sit in the counter that
    // gates readiness.
    // A row naming a volume that does not exist is counted as well as
    // pending, not instead of it: for the first few moments that is simply a
    // row recorded ahead of its volume, and only the grace period tells the
    // two apart. Reporting it is what makes #15 visible while it happens.
    let (pending, blocked, orphaned) =
        w.exports.iter().filter(|r| r.state == WireState::Pending).fold(
            (0u64, 0u64, 0u64),
            |(p, b, o), r| {
                if ctx.is_blocked(r) {
                    (p, b + 1, o)
                } else if ids.contains(&r.volume_id) {
                    (p + 1, b, o)
                } else {
                    (p + 1, b, o + 1)
                }
            },
        );
    s.store(&s.volumes, volumes);
    s.store(&s.bytes_virtual, virt);
    s.store(&s.bytes_allocated, alloc);
    s.store(&s.exports_total, w.exports.len() as u64);
    s.store(&s.exports_active, w.count(WireState::Active) as u64);
    s.store(&s.exports_pending, pending);
    s.store(&s.exports_blocked, blocked);
    s.store(&s.exports_orphaned, orphaned);
    s.store(&s.exports_draining, w.count(WireState::Draining) as u64);
    #[cfg(feature = "iscsi")]
    let luns = match &ctx.shared_iscsi {
        Some(t) => t.lun_count().await as u64,
        None => 0,
    };
    #[cfg(not(feature = "iscsi"))]
    let luns = 0u64;
    s.store(&s.luns_wired, luns);
    drop(w);
    #[cfg(feature = "iscsi")]
    s.store(&s.portals, ctx.portals.lock().await.len() as u64);
    s.store(&s.subsystems, ctx.subsystems.lock().await.len() as u64);
    s.publish_metrics();
}
