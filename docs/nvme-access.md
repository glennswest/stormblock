# Who may connect over NVMe/TCP (#210)

Until #210 a node served every volume it exported as a namespace of **one**
subsystem that admitted **any** host. pve connected to forge's `:4420` with no
arrangement and saw 71 namespaces: every sealed golden, every OS release and
every machine's boot clone, read-write. Now:

- **A volume is served to a named host**, from a subsystem of that host's own,
  whose only allowed host is that host's NQN. A host sees exactly what was
  attached to it.
- **The shared subsystem** (`--nvmeof-nqn`) **admits no host** unless the
  configuration says otherwise.
- **A sealed golden is never on the shared subsystem**, and is served
  write-protected to the one host that reads it.
- **DH-HMAC-CHAP**: a host can be given a secret it must prove it holds, so
  presenting another host's NQN is not enough.
- **TLS 1.3** (#822): a host can be given a key its connections are encrypted
  with, and is then refused in the clear.
- **A key held is a key asked for**: on every subsystem, on both listeners and
  on discovery. Only a machine's firmware, on its own boot subsystem, goes by
  its NQN.

## What a host sees

One listener (`:4420`) carries several subsystems:

| subsystem | admits | holds |
|---|---|---|
| `<nqn>` (the shared one, `--nvmeof-nqn`) | nobody; or `[nvmeof] allowed_hosts`; or anyone with `allow_any_host = true` | raw drives (`export_drives`), and volumes attached without a host |
| `<nqn>:host:<16 hex>` | the one host NQN it was made for (hex = SHA-256 of that NQN) | what was attached, exported or claimed for that host |
| `<nqn>:host:<name>` | a boot host's NQNs: `nqn.2026-09.lo.storm:host-<name>` and the same for each alias and the tag it claimed as | that machine's boot clone |

- **Connect** to a subsystem the host is not allowed on is refused with
  *Connect Invalid Host* (status type 1, code 0x84, Do Not Retry, DW0 naming
  HOSTNQN); to a subsystem the node does not have or is withdrawing,
  *Connect Invalid Parameters* (status type 1, code **0x82**, DW0 IATTR=1,
  IPO=256: SUBNQN). Linux prints the latter as "Connect Invalid Data
  Parameter, subsysnqn"; until #818 it was 0x80, which Linux prints as
  "Connect incompatible format".
- **Discovery** lists only the subsystems the asking host may connect to: a
  host given nothing is told of nothing. A host that holds a key proves it to
  discovery as well (#822), so nobody learns a host's exports by giving its
  name. A host with no key is taken at its word, unless `require_dhchap` is
  set: then it is shown firmware's boot subsystems alone. A record of a
  subsystem the host needs TLS for says so (TREQ required, TSAS TLS 1.3).
- A host subsystem goes when its last namespace does (a boot host's stays, with
  its hosts and secret, for the next claim).
- **An NSID is never handed out twice in a subsystem** (#96). An attach's
  address names the subsystem and the NSID, and in a shared subsystem the NSID
  is all that tells two volumes apart. So a detached volume's NSID goes to
  nobody: the next attach gets one above every NSID the subsystem has ever
  handed out, and the high-water marks survive a restart in
  `<data_dir>/nsid_high.json`. An address someone still holds then finds
  nothing, never another volume. Identify Controller's NN covers the
  subsystem's mark and the next 1024, so a host that connected earlier finds
  later namespaces within it. An NSID asked for explicitly (an export's
  `nsid`) is honoured.
- **One volume is never two namespaces of one subsystem.** The namespace's
  NGUID is the volume id; two NSIDs with one NGUID is what the kernel reports
  as `duplicate IDs in subsystem`. Attaching a volume that is already served
  there answers with the NSID it has.

A node with several storage NICs (`[storage] interfaces`, #90) lists each
subsystem once per address in the discovery log and in an attach reply's
`addresses`; see [storage-network.md](storage-network.md#several-nics-multipath-90).

## Attaching for a host

Every door that serves a volume over NVMe/TCP takes the host:

```bash
# /api/v1 — any engine volume
curl -X POST http://node:9090/api/v1/volumes/<uuid>/attach \
  -d '{"transport":"nvme-tcp","host_nqn":"nqn.2014-08.org.nvmexpress:uuid:…","dhchap":true}'
# → {"transport":"nvme_tcp","nqn":"nqn.…:host:1f2e…",
#    "addresses":[{"traddr":"10.0.0.5","trsvcid":4420}],"nsid":1,
#    "host_nqn":"nqn.2014-08…","dhchap_secret":"DHHC-1:01:…:"}

# /v1 (the CSI contract): the same two optional fields on attach
curl -X POST http://node:9090/v1/volumes/<id>/attach \
  -d '{"node":"n1","mode":"read_write","transport":"nvme_tcp","host_nqn":"nqn.…"}'

# exports: nqn and port are in the reply now
curl -X POST http://node:9090/api/v1/exports \
  -d '{"volume_id":"<uuid>","protocol":"nvmeof","host_nqn":"nqn.…"}'

# a claim other than a boot claim
curl -X POST http://node:9090/api/v1/synonyms/<ns>/<name>/claim -d '{"host_nqn":"nqn.…"}'
```

- `host_nqn` must start `nqn.` and fit in 223 bytes.
- **Without `host_nqn`** the volume goes on the shared subsystem — refused
  (400, naming `host_nqn`) when the shared subsystem admits no host, and
  always refused for a sealed golden.
- `mode: "ro"`, and any sealed volume, is a **write-protected namespace**:
  Identify Namespace sets NSATTR bit 0, which makes the host's block device
  read-only, and writes are refused with *Namespace is Write Protected*.
- `GET /api/v1/volumes/{id}/attach` lists the host subsystems serving the
  volume (`hosts`); `DELETE …/attach?host_nqn=…` withdraws it from one host,
  plain `DELETE` from every host.
- A volume served to a host is busy: deleting it is refused while it is
  (`what_is_serving` names the subsystem).
- **Holders** (#276). One volume attached to one host is one namespace (one
  NSID per volume, the NGUID is the volume's id). When several users of that
  host attach it — two builds on one build box reading the same input golden
  — each names itself as `holder` on the attach
  (`{"transport":"nvme-tcp","host_nqn":"…","holder":"job-1234"}`) and on the
  detach (`DELETE …/attach?host_nqn=…&holder=job-1234`); the namespace stays
  until the last holder releases it, and the detach's reply says whether it
  went (`namespace_removed`). An export holds its namespace as
  `export:<id>`. An attach that names no holder is the anonymous holder, so
  callers that send none behave as before — but then one detach takes the
  namespace from every one of them. A plain `DELETE …/attach` (every host),
  a volume being deleted and a released boot clone take it from every
  holder.
- **No lease, no idle timeout.** An export, and the connection a host makes
  to it, last until they are deleted or the host disconnects; the target
  answers keep-alives and enforces no keep-alive timeout of its own. A
  connection that ends is logged with its reason (`host_closed`, `reset`,
  `protocol_error`, `io_error`, …), its host, controller, queue, how long it
  lived, how many commands it served and its last command (#276).

## Boot claims

A boot claim (`POST /api/v1/synonyms/boothost/<tag>/claim`) takes no options,
and needs none: stormbootx presents `nqn.2026-09.lo.storm:host-<name>`, with
`<name>` the host name the claim reply gives. The engine serves the clone from
`<nqn>:host:<name>`, admitting that NQN, the same for each of the host's
aliases and for the tag it claimed as. The reply's `attach` carries the
subsystem, port, NSID and `host_nqns`. The next boot's clone lands in the same
subsystem and the released one leaves it. No firmware change is needed. The
template is `[nvmeof] boothost_host_nqn` (`{name}` is replaced).

**The node connects as the host its clone admits** (#443). `boot-claim` adds
`hostnqn=` to the URI it hands back. The value is the node's
`STORMBLOCK_HOST_NQN` when the reply's `host_nqns` admits it, else the first of
`host_nqns`, else `nqn.2026-09.lo.storm:host-<tag>`. The URI travels with the
slab path to `boot-local`, the handover record and `adopt-ublk`. So the engine
after switch_root, which has no `STORMBLOCK_HOST_NQN`, presents the same name
as the initramfs. 12.25's did not: it presented
`nqn.2024.io.stormblock:initiator`, and forge refused it (status 0x8308). One
clone serves one host: a host forge has never seen claims a clone of its own
(through `boothost/default`), never another host's (#445).

**One clone, one host** (owner, #445): a clone is claimed by exactly one host,
and its subsystem admits only that host. A host forge has never seen is never
refused; it gets a fresh clone of its own. A second host never gets access to
another host's clone; it gets its own. A host's next claim releases its
previous clone (after the #97 grace): out of the host's subsystem, its exports
dropped, deleted, and its slots erased by the node's erase level before
reuse (#286). The host keeps its subsystem and finds the new clone there. The
release touches no other host's clone.

On a node without the shared listener (no NVMe-oF target at startup), a claim
is served from the volume's own subsystem, `<serve prefix>:vol-<uuid>` at
NSID 1, with the same allowed hosts. It is a subsystem of the one `[serve]`
NVMe listener, the same listener as every `/serve/v1` export (#188), never a
listener of its own (#98). A claim that names no host gets that subsystem only
where the node admits any host. A claim is never served as a namespace number
in the shared subsystem: on a node that serves no per-volume subsystems,
an unnamed claim gets no address (#98).

## DH-HMAC-CHAP

`"dhchap": true` on an attach (or `[nvmeof] require_dhchap = true` for every
host) gives the host a secret, returned once as `dhchap_secret` in the form
`nvme connect --dhchap-secret` takes (`DHHC-1:01:<base64>:`, a 32-byte key
transformed with SHA-256). From then on every queue that host opens must
authenticate before anything else runs:

```bash
nvme connect -t tcp -a 10.0.0.5 -s 4420 -n nqn.…:host:1f2e… \
  --hostnqn nqn.2014-08.org.nvmexpress:uuid:… --dhchap-secret 'DHHC-1:01:…:'
```

- The Connect response sets **ATR** (bit 17); until the exchange succeeds, any
  command but Authentication Send/Receive is answered *Authentication
  Required* (status type 1, code 0x91).
- **NULL DH group, SHA-256/384/512, unidirectional.** Linux offers the NULL
  group whenever it is not asked for secure concatenation. A host that asks
  the controller to authenticate too (`--dhchap-ctrl-secret`) is refused, as
  Linux's own target refuses it without a controller key.
- A wrong secret, or none, ends the queue after *Failure1*.
- A host keeps its secret: a later attach without `dhchap` does not remove it.
  It goes with the last volume served to the host; an enrolled host's stays
  ([below](#enrolment)).
- The engine's own initiator (`nvme-tcp://` drives, `image build`'s golden
  reader) answers with the secret its spec carries, or
  `$STORMBLOCK_DHCHAP_SECRET`. A secret never goes in a URI.
- A drive's own secret (#213) goes beside its path:
  - over HTTP, `POST /api/v1/drives {path, dhchap_secret}`;
  - in config, `[[drives]] dhchap_secret` or `dhchap_secret_file`.

  It is kept with the open drive (reconnects use it) and never echoed or
  written down; `GET /api/v1/drives` says `dhchap: true`. This is how a RAID
  head attaches a leg whose host was given a secret by the leg's engine
  (`dhchap: true` on its attach).
- Wire format and every HMAC input are Linux's
  (`drivers/nvme/{common,host,target}/auth.c`); the HMAC is pinned by RFC 4231
  vectors.

## TLS

`"tls": true` on an attach, an export, a claim or a `/serve/v1` export (or
`[nvmeof] require_tls = true` for every host) gives the host a TLS PSK,
returned as `tls_psk` in the interchange form nvme-cli takes
(`NVMeTLSkey-1:01:<base64>:`). From then on its connections are TLS 1.3 or
refused:

```bash
nvme check-tls-key --keyring .nvme --insert --identity 1 --keydata 'NVMeTLSkey-1:01:…:' \
  --hostnqn nqn.2014-08.org.nvmexpress:uuid:… --subsysnqn nqn.…:host:1f2e…
nvme connect -t tcp -a 10.0.0.5 -s 4420 -n nqn.…:host:1f2e… --tls \
  --hostnqn nqn.2014-08.org.nvmexpress:uuid:… --dhchap-secret 'DHHC-1:01:…:'
```

A Linux host needs `CONFIG_NVME_TCP_TLS` and a running `tlshd` (ktls-utils).

- **One port.** The target tells TLS from the clear by a connection's first
  byte, so `:4420` and the `/serve/v1` listener carry both.
- **The key names the host.** The TLS PSK is derived from the host's key for
  one host NQN and one subsystem NQN, and its identity names both. A Connect
  that says anything else is refused (*Connect Invalid Host*).
- **What is spoken** (`src/target/nvmeof/tls.rs`): TLS 1.3, a PSK with an
  ephemeral X25519, P-256 or P-384 exchange (`psk_dhe_ke`), and
  `TLS_AES_128_GCM_SHA256` or `TLS_AES_256_GCM_SHA384` by the key's hash. No
  certificate, no 0-RTT, no resumption, nothing older. It is written on `ring`
  because rustls takes no external PSK. Its key schedule is checked against
  RFC 8448, its derivations against libnvme's and the kernel's vectors, and
  its handshake against the `openssl` command line, both ways.
- **Against a later quantum computer** the exchange's curves protect nothing;
  the 256-bit random PSK in the key schedule does, for as long as it stays
  secret. There is no post-quantum key exchange here.
- **Rekeying.** A sender changes its key every 2^24 records (256 GiB of large
  I/O), as RFC 8446 §5.5 asks. A Linux initiator whose kernel does not follow
  a TLS KeyUpdate drops the connection then and reconnects.
- **Discovery takes the TLS key alone** as proof, with the key inserted for
  `--subsysnqn nqn.2014-08.org.nvmexpress.discovery` too. A host with only a
  DH-HMAC-CHAP secret cannot use `nvme discover`: nvme-cli (2.16) gives a
  discovery controller no secret, though the kernel takes one. It connects by
  the NQN its attach answered, which needs no discovery.
- **What stays readable:** the PSK identity, which is the two NQNs, and the
  size and timing of records.
- **The engine as the host** opens with the key its spec carries, or
  `$STORMBLOCK_NVME_TLS_KEY`; with a key it never falls back to the clear. A
  drive's key goes beside its path: `POST /api/v1/drives {path, tls_psk}`,
  `[[drives]] tls_psk` or `tls_psk_file`; `GET /api/v1/drives` says
  `tls: true`. A mirror's and a ship's request take `dhchap_secret` and
  `tls_psk` too. Peer attaches, pulls, replication and `image build`'s golden
  reader ask for both keys and use them.

## Enrolment

A host that attaches often, or that should not read its keys from an attach's
reply, is enrolled:

```bash
curl -X POST http://node:9090/api/v1/nvme-hosts -d '{"host_nqn":"nqn.2014-08…"}'   # admin
# → 201 {"host_nqn":"…","dhchap_secret":"DHHC-1:01:…:","tls_psk":"NVMeTLSkey-1:01:…:"}
```

- The keys are answered **this once**. Attaches for the host never repeat
  them, and they outlast every volume it is given. `"dhchap": false` or
  `"tls": false` leaves one out.
- Enrolling again makes new keys. The old ones open nothing from then on;
  connections already made go on.
- `GET /api/v1/nvme-hosts` (node token): the node's rules, who holds which key
  (never the key), and `unprotected`: each host that connected without proof
  or in the clear since the start, with counts. Those are the hosts
  `require_dhchap` and `require_tls` would shut out. Also counted:
  `stormblock_nvmeof_unprotected_connects_total{why}`.
- `DELETE /api/v1/nvme-hosts/{host_nqn}` (admin) takes the keys away.

## Crypto profiles

`[management] crypto_profile` says which cryptography a deployment may use:

| profile | NVMe/TCP |
|---|---|
| `default` | as above |
| `china-sm` | TLS 1.3 with `TLS_SM4_GCM_SM3` for every connection, between engines only (#874) |
| `fips` | refused: `ring` is not a validated module (#873) |

Refused means every NVMe/TCP attach, claim and connection, as target and as
initiator, firmware's boot included (the owner's decision on #822). A
deployment under `fips` uses local volumes until its transport is built.

### `china-sm`

**`china-sm` uses the national algorithms. It is not a certified product**, and
nothing should call it one: certification is of a product, by a test centre.
RFC 8998 is informational; TLCP (GB/T 38636) is another protocol and is not
spoken here.

- **On the wire:** TLS 1.3, `TLS_SM4_GCM_SM3` (0x00C6), a PSK with an ephemeral
  curveSM2 exchange, HKDF and HMAC on SM3. No other suite or group is offered
  or taken, and nothing is in the clear: discovery and firmware's subsystems
  included. There is no certificate, so no SM2 signature.
- **The key** is a format of this engine's, because NVMe/TCP defines its PSKs
  for SHA-256 and SHA-384 alone: `StormSM3TLSkey-1:<base64(key ‖ crc32)>:`, 32
  random bytes. The PSK is derived as NVMe's is, with SM3, and its identity
  reads `StormSM3v1 <host NQN> <subsystem NQN> <digest>`. **Only this engine
  speaks it, as target and as initiator**: no Linux host, VMM or firmware
  attaches over NVMe/TCP under this profile.
- **The TLS key is the host's only proof.** DH-HMAC-CHAP is defined for SHA-2
  alone, so it is neither asked nor answered: `"dhchap": true` on an attach
  or an enrolment is refused, `[nvmeof] require_dhchap = true` stops the
  engine from starting, and an enrolment leaves the secret out. Every attach
  for a host is given a TLS key without asking.
- **Firmware boot is refused.** Firmware can hold no key, so a boot claim is
  answered with no address. Machines boot from a local disk.
- **Both ends run the profile.** The key's kind decides the cryptography, and
  each profile takes its own kind alone, so engines of different profiles do
  not connect. An initiator with no configuration of its own takes it from
  `STORMBLOCK_CRYPTO_PROFILE`.
- **Changing a node's profile:** connections already made go on until they
  close; restart the engine. A host whose key is of the other kind gets a new
  one at its next attach; an enrolled host is enrolled again.
- **SM4 is slower than AES here**: it is a table in software (RustCrypto's
  `sm4`), with no use of the CPU's SM4 instructions, and its timing depends on
  the data to whoever shares the CPU's cache.

SM4-GCM is checked against RFC 8998's vector, SM3 against GB/T 32905's, the
key's derivation against the `openssl` command's HMAC-SM3, and the handshake
against Tongsuo's `openssl`, as client and as server
(`ci-nvme-sm-verify.sh`).

## Checked with the Linux kernel as initiator

`ci-nvme-hosts-verify.sh` (run on dev: `sc-build 'bash ci-nvme-hosts-verify.sh'`)
needs no root. It starts the engine on dev with volumes attached for named
hosts, then boots dev's own kernel in QEMU from an initramfs holding
nvme-cli and the nvme-tcp/nvme-auth modules, and runs what an operator would:
`nvme discover` as a host given nothing (no subsystem listed) and as H1 (its
own only); `nvme connect` to the shared subsystem and to another host's
subsystem (the kernel logs *Connect for subsystem … is not allowed*); H1's
clone read/written and its golden a read-only block device that refuses a
write; H2 without its secret (`no key`), with another host's (`authentication
failed`), and with its own (`authenticated with hash hmac(sha256) dhgroup
null`). Since #392 it also writes 1 MiB past the 8 KiB in-capsule allowance
(R2T and H2CData), and connects H1 with header and data digests (`nvme
connect -g -G`) for an R2T write, an in-capsule write and reads, with no
digest error or C2HTermReq on either side.

Since #822 also: discovery as H2 without its secret (nothing) and with it (its
own subsystem; the controller made through `/dev/nvme-fabrics`), and a host
with a TLS key, refused in the clear, then discovering and connecting with
`--tls` through tlshd. That last part needs ktls-utils; without it the
script says `NOT RUN`.

## PDUs as the transport specification has them (#392)

Both targets (the engine's and `stormboot-serve`) read every PDU through
`stormblock_nvmeof::pdu::read_pdu_with`, which checks what a header claims
before reading any of its body:

- the type is one a host sends (ICReq, CapsuleCmd, H2CData, H2CTermReq); a
  controller's PDU from a host, or an unknown type, is refused;
- the header length is that type's (128, 72, 24, 24), the PDU length is not
  shorter than the header and its digest nor past the largest PDU taken
  (#407), and the data offset is at or past the header and its digest with
  data after it (padding up to it is skipped), or 0 with no data;
- the digest flags are the ones the connection negotiated (a capsule carries
  the data digest flag only when it carries data, as Linux sends it);
- H2CData's DATAL is the length it carries.

A **header digest** that does not match is fatal. A **data digest** that
does not match fails that command with Transient Transport Error (status
0x22, the host may send it again) and the connection goes on. Each H2CData
PDU must answer the R2T outstanding for its command: the R2T's command and
transfer tag, starting where the previous one ended, no more than
MAXH2CDATA, within the R2T, and LAST_PDU on the one that completes it and no
other. H2CData with no R2T outstanding is fatal; it used to be dropped.

A fatal error is answered with a C2HTermReq (its Fatal Error Status, and the
byte offset of the field at fault for Invalid PDU Header Field and
Unsupported Parameter, with up to 152 bytes of the PDU's header) and the
connection is closed. An ICReq asking for a PDU format version other than 0,
or a host PDU data alignment (HPDA) the target does not pad to, is
Unsupported Parameter. An H2CTermReq from the host closes the connection
quietly. C2HData's data offset counts the header digest when one is
negotiated (it named the digest's first byte before).

## Configuration

`[nvmeof]`:

| key | default | |
|---|---|---|
| `allow_any_host` | `false` | the shared subsystem admits any host (the old behaviour; said on every boot) |
| `allowed_hosts` | `[]` | host NQNs the shared subsystem admits otherwise |
| `require_dhchap` | `false` | every attach gives its host a secret, and a host with none is refused (#822) — except boot hosts: a claim is unauthenticated and firmware cannot be handed a secret, so a boot subsystem is bound by NQN only |
| `require_tls` | `false` | every attach gives its host a TLS key, and a connection in the clear is refused, boot hosts excepted (#822) |
| `boothost_host_nqn` | `nqn.2026-09.lo.storm:host-{name}` | what a boot host presents |

## Transfer size: an extent per command (#407)

Every target (shared, forge, host subsystems, `/serve/v1`) advertises MDTS
11 (8 MiB, in 4 KiB pages) and MAXH2CDATA 8 MiB, so an extent of either
class (1 MiB hot, 8 MiB bulk) moves as one command. Until #407 it was MDTS
5 (128 KiB): a 1 MiB extent was 8 commands. A read or write asking for more
than MDTS is refused (Invalid Field in Command, DNR) before any buffer is
made for it, and a PDU longer than 32 MiB plus headers drops the
connection: its length is the peer's word, read before anything is
authenticated.

The engine's initiator reads the target's MDTS at attach and sizes its
commands by it, within its own limit and a 16-bit NLB: an older target
(forge 13.7 says 128 KiB) gets 128 KiB commands as before. Its writes go
in-capsule (only our targets take them that way; IOCCSZ says 8 KiB). The
attach log line names the transfer and the path MTU (`jumbo` at 9000 or
more); a flow-over from a remote source reports both in health
(`flow_over.source_path`). `STORMBLOCK_NVME_MAX_TRANSFER` (bytes) sets both
sides, for measuring.

## Tuning on the storage LAN (#411)

What #411 asked for, and where each stands:
- **Header and data digests:** off. The engine's initiator asks for neither
  in its ICReq, and the target uses what the initiator asks (the Linux
  initiator too, unless given `--hdr-digest`/`--data-digest`). No CRC per PDU.
- **TCP_NODELAY:** set on every initiator connection and every connection the
  target accepts.
- **I/O queues:** 8 connections per path (`STORMBLOCK_NVME_TCP_QUEUES`,
  #410). Each carries one command at a time; several on one connection is
  #433. Every answer is checked against its command: its CID, its data
  offset, and a read's length. An answer that is not the command's is a
  connection out of step: dropped, and the command retried on a new one
  (#574). A command abandoned before its answer closes its connection, since
  its answer would otherwise be read by the next command on it.
- **Jumbo frames:** the link's MTU, which the initramfs takes from DHCP
  (#425); health's `flow_over.source_path` says the path MTU (#407).
- **Socket buffers:** left to the kernel. Linux grows a TCP socket's buffers
  with the connection (up to `net.ipv4.tcp_rmem`/`tcp_wmem`); setting
  `SO_RCVBUF`/`SO_SNDBUF` fixes the size and turns that off. A node that
  wants more raises those sysctls, which is the node network's (stormpump).

## Files

`<data_dir>/nvme_hosts.json` (mode 0600 — it holds the secrets): every host
subsystem, its hosts and their secrets, and its namespaces with their NSIDs.
The keys themselves are in `<data_dir>/nvme_credentials.json` (0600, #822),
with the ones other engines gave this one. The DH-HMAC-CHAP secrets are in
`nvme_hosts.json` as well: an engine from before #822, after a rollback, reads
that file alone and would otherwise admit the host by its name. It is written before a key is
handed out. If it does not parse, no host but firmware is admitted until it
does.

`nvme_hosts.json` is put back on the target at startup, before anything is served, because an NQN
and an NSID are an address a machine has written down. A volume that is gone,
or an NSID that is taken, is dropped from the record with a warning.

Attach records on the shared subsystem (`/v1` and `/api/v1` attaches without a
host) are restored at startup too. They were persisted and never put back, so
after a restart a record named an NSID that nothing served — until the next
attach of *another* volume took it, and the first volume's consumer read that
one. A record for a sealed golden is dropped; so is an export of one (left
recorded, `pending_restart`, to be re-exported for a host).

## Rollout

**Proof and TLS (#822)** go the way `[serve] allow_any_host` went (#212). A key
asked for is enforced at once. `require_dhchap` and `require_tls` are off by
default until every caller asks for its keys and uses them, because turning
them on refuses every host that does not. `unprotected` on `GET
/api/v1/nvme-hosts` (`unprotected_hosts` on `GET /api/v1/forge`) names those
that are left.

**Named hosts (#210).**

The shared subsystem closing is a change for every caller that attaches without
naming a host. On a node whose clients do not send `host_nqn` yet, set
`allow_any_host = true` (it is logged loudly) until they do. Boot claims need
nothing from the firmware. Callers: stormcentral (`sc-build-out`),
stormstorage (RAID legs), rustkube-node, stormblock-csi, stormvm.

**`/serve/v1` serves its own exports only (#217).** Its reconciler wires the
exports `/serve/v1` made (`ExportEntry.serve`; an entry from before the mark
is recognised by serve's per-volume name, `<nqn_prefix>:vol-<volume>`, and no
host binding). An export made through `/api/v1/exports` stays the engine's:
- a host-bound one only on its host's subsystem, at its own NSID;
- a shared one only on the shared subsystem, at its own NSID;
- a wiring row an earlier engine made for one drains, closing its portal.

The engine, for its part, does not restore serve's exports (NSID 1 of their
own subsystem) onto its shared subsystem at start.

**`/serve/v1`'s own subsystems, bound to a host (#212).** Each serve export
is a subsystem of its own on the serve listener (`[serve] portal_base`, one
port for all of them since #188). It drains on its own: a withdrawn export's
subsystem refuses new Connects, serves the connections it has, and goes when
its own count reaches zero.
- **Exports of one volume share its subsystem** (`<nqn_prefix>:vol-<volume>`,
  #818). A new export of a volume whose old export is draining serves the
  subsystem from its answer on: it takes Connects again and admits the new
  export's hosts. The old export then lets go at once without closing it or
  removing its namespace, and the volume stays advertised. The subsystem goes
  with the last export that holds it. Until #818 the old export's drain refused
  the new export's first Connect, and its release took the subsystem off the
  listener, so a host answered `ACTIVE` found "unknown subsystem" 50 ms later
  (sbregistry's golden reads on forge1). Two live exports of one volume admit
  both exports' hosts.
- `POST /serve/v1/exports {volume_id, protocol: "nvme-tcp", host_nqn}` (and a
  `/serve/v1/volumes` create with `export: true, host_nqn`) binds the export
  to that host. Its subsystem admits that NQN alone, and discovery on the
  portal shows it to that host only. The host is kept on the wiring row, so a
  restart serves it the same way, and the export's JSON names it.
- `[serve] allow_any_host` is `false` by default (the owner's decision A on
  #212, made once every caller sent `host_nqn`: stormblock-registry#102,
  #119, rustkube-node#236, in release 12.74). An export naming no host is
  refused (400, on `/serve/v1/exports` and on a `/serve/v1/volumes` create,
  before any volume is made), and a row from before host binding is wired
  admitting no host. The count of such rows is said at start.
- `allow_any_host = true` reopens it: an export naming no host admits any
  host, with a warning at every start.
- `dhchap` and `tls` on either request give the host its keys, answered as
  `dhchap_secret` and `tls_psk` in the reply to the create alone (#822).
- `host_nqn` is for `nvme-tcp` exports; an iSCSI export taking one is a 400.
