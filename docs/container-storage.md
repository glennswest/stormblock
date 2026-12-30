# Container storage (#877)

Images, container roots and data volumes of one machine as thin volumes, for a
container runtime: stormpod, or podman through a containers/storage driver.
There is no overlayfs.

- **A layer** is a sealed volume: a clone of the layer below it with the
  layer's tar unpacked on top (whiteouts obeyed). Its ext4 is the image up to
  that layer. What it shares with the one below is stored once.
- **An image** is its top layer and its config.
- **A root** is a clone of that layer. It takes room for what it writes.
- **A data volume** is a clone of an empty ext4 or XFS.

Pulled layers are named by their OCI chain id, so images with a common base
share its volumes and a layer here already is not fetched.

## Setting it up

`[containers]` in the config (`deploy/lite/stormblock.toml` is StormCOS Lite's):

| key | default | |
|---|---|---|
| `store` | none | A partition, or a file, that is this engine's store. A missing file is made (`0600`, its space reserved with `fallocate`). A blank device or file becomes a slab. One that holds anything else is an error and is not written to. It is never exported as a drive. Unset: the slabs the engine has |
| `store_size` | half of what is free | the size of a file made here |
| `namespace` | `containers` | the volumes' namespace |
| `image_size` | `32G` | the size of an image's filesystem, and of a root; thin |
| `template` | none | a sealed ext4 template of `image_size` images start from. Unset: the engine makes and seals one the first time, and clones it from then on. No filesystem is made per container |
| `ca_files` | none | CA certificates (PEM) a registry may be signed by, beside the public ones |

`systemd/stormblock.service` starts it with no target listening: the API is on
`127.0.0.1:9090`, with the node's token (`<data_dir>/api_token`). The token is
enough for every request here, deletes included: the surface reaches only what
was made through it. `deploy/build-rpm.sh STORMBLOCK OUTDIR` makes the package
(program, unit, config, `ublk_drv` in `modules-load.d`).

## Devices

A volume is a local **ublk** device, `/dev/ublkbN`. The kernel needs `ublk_drv`
and io_uring. Where there is no `/dev/ublk-control`, an attach answers with an
NVMe/TCP export instead (`transport` in `GET /`), which needs the target
running and an NVMe/TCP host in the kernel. StormKernel has no NVMe/TCP host
(stormkernel-nvme#25); its ublk is stormkernel#579 and stormkernel-block#137.

## The API

Under `/api/v1/container-storage`. An error is `{error, code, reason}`.

| request | |
|---|---|
| `GET /` | `driver`, `filesystem`, `transport`, `namespace`, `image_size_bytes`, counts, `usage`, `quota`, `pool`. `unrecorded`: volumes of the namespace no record names |
| `POST /images {reference, auth?, platform?, plain_http?, ca_pem?, wait?}` | A pull. `202` and a job; with `wait`, `201` and the image. `200` and the image for a digest that is here. `reference` names its registry (`docker.io/library/fedora:44`, `forge…/x@sha256:…`). `auth` is `{username, password}` or `{token}`, used for this pull and not kept |
| `GET /pulls`, `GET /pulls/{id}` | `state` (`pulling`, `done`, `failed`), layers and bytes done and in all, `error`. In memory: a restart ends a pull, and the layers it finished are kept |
| `GET /images[?reference=]`, `GET /images/{key}` | `key`: the digest of the manifest, index or config, or a name (percent-encoded). One image comes with `manifest` and `config`, byte for byte |
| `DELETE /images/{key}[?force=true]` | By a name while it has others: the name only (`untagged`). Else the image and the layers nothing else needs. `409` while a root or a layer was made from it; forced, those keep its layers until they go |
| `POST /layers {id?, kind?, image? \| parent?, size?, fs?, owner?, labels?}` | `kind` `root` (default), `layer` (to write and seal) or `data`. No image and no parent: empty. `201`; `200` for the same request again. `size` is at least the image's |
| `GET /layers[?kind=]`, `GET /layers/{id}` | the record, `allocated_bytes`, `own_bytes` (not shared), `sealed`, `device`; `missing` when its volume is gone |
| `DELETE /layers/{id}` | `409` while attached or something was made from it |
| `POST`, `GET`, `DELETE /layers/{id}/attach` | as `/api/v1/volumes/{id}/attach`: `device_hint` is the device. A sealed layer is attached read-only |
| `PUT /layers/{id}/diff[?digest=&diff_id=]` | body: the layer's tar, plain, gzip or zstd, unpacked into a layer or root that is not attached; both digests checked. After a failure the layer can only be deleted |
| `POST /layers/{id}/seal` | a written layer becomes one to clone. Its filesystem is checked first |
| `POST /layers/{id}/commit {id?, reference?, config?, manifest?, labels?}` | what a root holds now, as a new sealed layer, and an image of it with `config` |
| `PUT /layers/{id}/size {size}` | grows the volume, and its ext4 when it is mounted on this machine. A root made larger than its image is grown this way after its first mount |

**A commit** freezes the mounted filesystem (`FIFREEZE`), takes a snapshot and
thaws it; the container goes on. `held_ms` is how long its writes waited. The
journal is replayed and the filesystem checked on the snapshot. `consistency`
says how it was held: `frozen`; `synced` where the filesystem cannot be frozen;
`unmounted`; `crash` when the volume is served to another host.

**Limits.** `PUT /api/v1/namespaces/containers/quota {max_volumes, max_bytes}`
bounds them together; `size` bounds one container.

## What it costs

`ci-containers-verify.sh`, 2026-12-29, a QEMU guest (Linux 7.3.6, 4 vCPU) on a
busy shared disk, the store a file on ext4; 100 roots of one image:

| | the disk as it is | its flushes nearly free |
|---|---|---|
| one durable 4 KiB write | 96 ms | 7 ms |
| a root, median | 189 ms | 46 ms |
| a commit: writes held | 543 ms | 298 ms |
| a commit: the new layer checked | 5.8 s | 8.2 s |

A root is answered when it is durable, so its time is mostly the disk's: about
two durable writes. Each root took one 1 MiB slot, for its own filesystem UUID.
The first empty filesystem of a size took 3.9 s, once. Not measured on NVMe or
on StormKernel.

## What a containers/storage driver calls

| graph driver | here |
|---|---|
| `Create(id, parent)` | `POST /layers {id, parent, kind: "layer"}` |
| `CreateReadWrite(id, parent)` | `POST /layers {id, parent}` |
| `ApplyDiff(id, tar)` | `PUT /layers/{id}/diff`, then `POST …/seal` |
| `Get(id)` | `POST /layers/{id}/attach`, then mount `device_hint` |
| `Put(id)` | unmount, then `DELETE /layers/{id}/attach` |
| `Remove(id)` | `DELETE /layers/{id}` |
| `Diff(id, parent)` | not here: mount both and compare (containers/storage's own naive differ) |
| `Status()` | `GET /` |

## Not here

- **A restart of the engine takes the devices with it** (#878). On a stormcos node the
  next engine adopts them; the service above does not do that, so containers
  are stopped before it is.
- **The changes of a layer as a tar** (#879), for a push of a committed image.
- **A quick check at a commit** (#882): the whole filesystem is walked.
- **XFS for images**: their tars are unpacked into ext4. Data volumes may be
  XFS.
