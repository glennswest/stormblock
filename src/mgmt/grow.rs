//! A volume grown together with the device that serves it (#883).
//!
//! Every grow of a volume in use goes through here: `spec.sizeBytes`,
//! `spec.grow`, `POST …/resize`, a claim's expansion. The device is asked
//! first whether it can follow (an attached one and a boot device this engine
//! adopted alike); one that cannot leaves the volume the size it was. Before,
//! a boot device was not found at all: the volume grew every five minutes and
//! its filesystem never did.

use crate::drive::BlockDevice;
use crate::mgmt::AppState;
use crate::volume::{VolumeError, VolumeId};

/// One grow at a time: a grow taken back must never cut one made after it.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Why a volume was not grown. It is the size it was.
#[derive(Debug)]
pub enum NotGrown {
    Volume(VolumeError),
    /// Its ublk device cannot be told the new size, and why.
    Device(String),
}

impl std::fmt::Display for NotGrown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotGrown::Volume(e) => write!(f, "{e}"),
            NotGrown::Device(why) => write!(f, "not grown: {why}"),
        }
    }
}

/// Grow `id` to `to` bytes and tell its ublk device. The device's path when
/// it has one. `to` may be the size the volume has: then only a device an
/// earlier grow did not reach is told.
pub async fn volume_and_device(state: &AppState, id: VolumeId, to: u64) -> Result<Option<String>, NotGrown> {
    let _one = ONE.lock().await;
    let from = {
        let vm = state.volume_manager.lock().await;
        let h = vm.get_volume_handle(&id).ok_or(NotGrown::Volume(VolumeError::VolumeNotFound(id)))?;
        let from = h.capacity_bytes();
        if to < from {
            return Err(NotGrown::Volume(VolumeError::ShrinkRefused { current: from, requested: to }));
        }
        if h.is_sealed() && to != from {
            return Err(NotGrown::Volume(VolumeError::Sealed(id)));
        }
        from
    };
    if let Some(why) = state.ublk_exports.lock().await.cannot_follow(id.0) {
        return Err(NotGrown::Device(why));
    }
    if to > from {
        state.volume_manager.lock().await.resize_volume(id, to).await.map_err(NotGrown::Volume)?;
    }
    let told = state.ublk_exports.lock().await.update_size(id.0, to);
    let why = match told {
        Ok(path) => return Ok(path),
        Err(why) => why,
    };
    // Taken back: nothing can have been written past the old end, which the
    // device never passed on.
    if to > from {
        let mut vm = state.volume_manager.lock().await;
        if vm.get_volume_handle(&id).is_some_and(|h| h.capacity_bytes() == to) {
            if let Err(e) = vm.shrink_volume(id, from).await {
                tracing::error!("volume {id}: grown to {to}, its ublk device did not follow ({why}), and it could not be put back to {from}: {e} (#883)");
            }
        }
    }
    Err(NotGrown::Device(format!("its ublk device did not follow: {why}")))
}

/// Grow the filesystem on `id` to `to` bytes, where the engine sees it
/// mounted (in any mount namespace, #690). What happened, in words.
pub async fn filesystem(state: &AppState, id: VolumeId, to: u64) -> Result<String, String> {
    let dev = state.ublk_exports.lock().await.device_of(id.0);
    let at = dev.as_deref().and_then(crate::mgmt::ublk_export::reach_of);
    let Some((mp, reach)) = at else {
        return Err("not mounted where the engine sees it: grown by the service that mounts it".into());
    };
    tokio::task::spawn_blocking(move || crate::fs::grow::grow_mounted(&reach, &mp, to)).await.unwrap_or_else(|e| Err(e.to_string()))
}
