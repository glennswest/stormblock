#!/usr/bin/env bash
# The stormblock package for StormCOS Lite (#877), not signed (StormStar signs
# what it is sent): `deploy/build-rpm.sh STORMBLOCK OUTDIR`, with the static
# program of
#   cargo build --locked --profile dist --target x86_64-unknown-linux-musl
set -euo pipefail
program=$(realpath "${1:?the static program}")
mkdir -p "${2:?output directory}"
out=$(realpath "$2")
cd "$(dirname "$0")/.."
if ldd "$program" 2>/dev/null | grep -q '=>'; then
    echo "$program is not static" >&2; exit 1
fi
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
commit=$(git rev-parse HEAD)
SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
export SOURCE_DATE_EPOCH
# A later commit's package is newer.
release=$(date -u -d "@$SOURCE_DATE_EPOCH" +%Y%m%d%H%M%S).g${commit:0:12}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
stage=$work/stage
install -D -m 755 "$program" "$stage/usr/bin/stormblock"
install -D -m 644 deploy/lite/stormblock.toml "$stage/etc/stormblock/stormblock.toml"
install -D -m 644 systemd/stormblock.service "$stage/usr/lib/systemd/system/stormblock.service"
install -D -m 644 systemd/95-stormblock-iouring.conf "$stage/usr/lib/sysctl.d/95-stormblock-iouring.conf"
install -D -m 644 LICENSE "$stage/usr/share/licenses/stormblock/LICENSE"
install -d "$stage/usr/lib/modules-load.d" "$stage/var/lib/stormblock"
echo ublk_drv > "$stage/usr/lib/modules-load.d/stormblock.conf"
rpmbuild -bb --quiet --define "_topdir $work/top" --define "_buildhost stormblock.invalid" \
  --define "use_source_date_epoch_as_buildtime 1" --define "build_mtime_policy clamp_to_source_date_epoch" \
  --define "VERSION $version" --define "RELEASE $release" --define "COMMIT $commit" --define "STAGE $stage" deploy/stormblock.spec
rm -f "$out"/stormblock-*.rpm
find "$work/top/RPMS" -name '*.rpm' -exec cp {} "$out/" \;
(cd "$out" && sha256sum stormblock-*.rpm)
