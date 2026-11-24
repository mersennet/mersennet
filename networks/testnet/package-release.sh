#!/usr/bin/env bash
set -euo pipefail

# Package a node release bundle for operators who do not have source access:
#   networks/testnet/package-release.sh [mersennet-binary ...]
#
# One binary per architecture (x86-64 and/or aarch64, read from the ELF
# header; default target/release/mersennet). Produces, per architecture,
# dist/mersennet-node-linux-<arch>-<gitsha>.tar.gz containing the binary, the
# canonical testnet config, the systemd unit, install.sh, a README and
# SHA256SUMS, plus dist/SHA256SUMS listing every tarball (signed), and
# dist/latest.json (x86-64 fields at the top, every architecture under
# "tarballs" and "binaries"). Publish to https://mersennet.com/downloads/.

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BINS=("$@")
[[ ${#BINS[@]} -gt 0 ]] || BINS=("$REPO_ROOT/target/release/mersennet")
for b in "${BINS[@]}"; do
    [[ -x "$b" ]] || { echo "error: binary not found at $b (cargo build --release --bin mersennet)" >&2; exit 1; }
done
# The architecture an ELF binary is built for, from its header (e_machine).
elf_arch() {
    python3 -c 'import sys
m = int.from_bytes(open(sys.argv[1], "rb").read(20)[18:20], "little")
print({0x3E: "linux-x86_64", 0xB7: "linux-aarch64"}.get(m, ""))' "$1"
}

SHA="$(git -C "$REPO_ROOT" rev-parse --short HEAD)"
DIST="$REPO_ROOT/dist"
mkdir -p "$DIST"
# x86-64 first: its lines lead SHA256SUMS, as before multi-architecture bundles.
ORDERED=()
for want in linux-x86_64 linux-aarch64; do
    for b in "${BINS[@]}"; do [[ "$(elf_arch "$b")" == "$want" ]] && ORDERED+=("$b"); done
done
[[ ${#ORDERED[@]} -eq ${#BINS[@]} ]] || { echo "error: a binary is neither x86-64 nor aarch64 (or listed twice)" >&2; exit 1; }
: > "$DIST/SHA256SUMS.all"
declare -A TARBALL_OF BINSHA_OF GLIBC_OF
for BIN in "${ORDERED[@]}"; do
ARCH="$(elf_arch "$BIN")"
NAME="mersennet-node-${ARCH}-${SHA}"
STAGE="$DIST/$NAME"
rm -rf "$STAGE" && mkdir -p "$STAGE"

install -m 0755 "$BIN" "$STAGE/mersennet"
install -m 0644 "$REPO_ROOT/networks/testnet/config.json" "$STAGE/config.json"
install -m 0644 "$REPO_ROOT/networks/testnet/mersennet.service" "$STAGE/mersennet.service"
install -m 0755 "$REPO_ROOT/networks/testnet/install.sh" "$STAGE/install.sh"
install -m 0755 "$REPO_ROOT/networks/testnet/mersennet-check" "$STAGE/mersennet-check"
install -m 0755 "$REPO_ROOT/networks/testnet/mersennet-heal" "$STAGE/mersennet-heal"
install -m 0755 "$REPO_ROOT/networks/testnet/mersennet-compact" "$STAGE/mersennet-compact"
install -m 0644 "$REPO_ROOT/networks/testnet/mersennet-heal.service" "$STAGE/mersennet-heal.service"

BIN_SHA="$(sha256sum "$STAGE/mersennet" | cut -d' ' -f1)"
GLIBC="$(objdump -T "$STAGE/mersennet" 2>/dev/null | grep -o 'GLIBC_[0-9.]*' | sort -t. -k2,2n -k3,3n -u | tail -1 || echo unknown)"
# objdump here may not read another architecture's binary: read the version strings.
[[ "$GLIBC" == GLIBC_* ]] || GLIBC="$(grep -ao 'GLIBC_[0-9][0-9.]*' "$STAGE/mersennet" | sort -t. -k2,2n -k3,3n -u | tail -1 || echo unknown)"
if [[ "$ARCH" == linux-x86_64 ]]; then
    BIN_NOTE="identical to the build running on the testnet validators."
else
    BIN_NOTE="built from the same commit as the build running on the testnet validators (${ARCH})."
fi

cat > "$STAGE/README.md" <<EOF
# Mersennet testnet node — release bundle ${SHA}

Chain ID 131071 · built from mersennet/mersennet@${SHA} · ${ARCH} · requires ${GLIBC/GLIBC_/glibc >= }

| File | Purpose |
|------|---------|
| \`mersennet\` | Node binary. sha256 \`${BIN_SHA}\` — ${BIN_NOTE} |
| \`config.json\` | Canonical testnet config. Never edit \`genesis\`, \`engine.chain_id\` or \`token_economics\`; adjust only \`rpc\`, \`ws\`, \`p2p.listen\` and paths. |
| \`mersennet.service\` | Hardened systemd unit. |
| \`mersennet-compact\` | Rewrites the chain database with only its live data (the installer runs it with \`--prune\`; \`--full\` for an archive node). |
| \`mersennet-heal\`, \`mersennet-heal.service\` | Self-heal: when the node exits 6 (on a branch it can no longer roll back), restore the latest snapshot and start it again. |
| \`install.sh\` | One-command install: binary to /usr/local/bin, config to /etc/mersennet, system user, data dir, service. |

## Install as a service (Ubuntu 22.04+/Debian 12+)

    sudo bash install.sh                                        # data in /var/lib/mersennet
    sudo bash install.sh --data-dir /mnt/blockstorage/mersennet # data on a mounted volume
    mersennet-check                                             # syncing? peers? disk?

## Or run in the foreground (no service)

    sudo install -m 0755 mersennet /usr/local/bin/mersennet
    mkdir -p ~/mersennet-node && cp config.json ~/mersennet-node/ && cd ~/mersennet-node
    mersennet --config config.json --mode full --rpc

The node generates its P2P identity at \`keys/node_key.json\` on first start,
replays history from the bootnodes (46.225.30.187, 46.225.183.192,
49.13.54.79 — TCP+UDP 30303) and then follows live gossip. Outbound-only
connectivity is enough; opening 30303 lets others sync from you.

Full guide: https://docs.mersennet.com/validators/run-a-node/
EOF

( cd "$STAGE" && sha256sum mersennet config.json mersennet.service install.sh mersennet-check mersennet-heal mersennet-heal.service mersennet-compact README.md > SHA256SUMS )
# Reproducible tarball: fixed mtimes (the commit time), sorted entries, no
# owner info, no gzip timestamp — re-running on the same commit yields the
# same bytes and the same checksum.
COMMIT_TIME="$(git -C "$REPO_ROOT" log -1 --format=%ct)"
( cd "$DIST" && tar --sort=name --mtime="@$COMMIT_TIME" --owner=0 --group=0 --numeric-owner -cf - "$NAME" | gzip -n -9 > "$NAME.tar.gz" && sha256sum "$NAME.tar.gz" > "SHA256SUMS.$ARCH" )
# The published directory also exposes a -latest symlink to this tarball;
# list it under that name too so `sha256sum -c SHA256SUMS --ignore-missing`
# works whichever filename the operator downloaded.
( cd "$DIST" && sed "s/$NAME.tar.gz/mersennet-node-${ARCH}-latest.tar.gz/" "SHA256SUMS.$ARCH" >> "SHA256SUMS.$ARCH" \
    && cat "SHA256SUMS.$ARCH" >> SHA256SUMS.all && rm -f "SHA256SUMS.$ARCH" )
rm -rf "$STAGE"
TARBALL_OF[$ARCH]="$NAME.tar.gz"; BINSHA_OF[$ARCH]="$BIN_SHA"; GLIBC_OF[$ARCH]="$GLIBC"
done
mv "$DIST/SHA256SUMS.all" "$DIST/SHA256SUMS"
# The manifest's top-level fields describe the first (x86-64) bundle.
BIN="${ORDERED[0]}"; ARCH="$(elf_arch "$BIN")"; NAME="mersennet-node-${ARCH}-${SHA}"
BIN_SHA="${BINSHA_OF[$ARCH]}"; GLIBC="${GLIBC_OF[$ARCH]}"
install -m 0755 "$REPO_ROOT/networks/testnet/bootstrap.sh" "$DIST/install.sh"
# Detached ed25519 signature over SHA256SUMS (the installer pins the public
# key, so a compromised download host cannot swap tarball + checksums).
SIGN_KEY="${MERSENNET_RELEASE_KEY:-$HOME/.mersennet/release-signing.key}"
if [[ -f "$SIGN_KEY" ]]; then
    openssl pkeyutl -sign -inkey "$SIGN_KEY" -rawin -in "$DIST/SHA256SUMS" -out "$DIST/SHA256SUMS.sig"
    openssl pkey -in "$SIGN_KEY" -pubout -out "$DIST/release-signing.pub" 2>/dev/null
    echo "signed SHA256SUMS with $(openssl pkey -in "$SIGN_KEY" -pubout 2>/dev/null | sed -n 2p | cut -c1-16)…"
else
    echo "WARNING: no release signing key at $SIGN_KEY — SHA256SUMS left unsigned" >&2
fi
# Machine-readable manifest: mersennet-check compares its binary against
# binary_sha256 to tell operators when an upgrade is available.
# The sha the binary itself reports (web3_clientVersion). Usually equals the
# bundle's commit; differs when a bundle is republished for installer/config
# changes with the same binary, and consumers comparing node builds must use
# this field, not "release".
# (A binary of another architecture cannot run here: then the commit is used.)
BUILD_SHA="$( ("$BIN" --version 2>/dev/null || true) | sed -n 's/^Mersennet\/[0-9.]*-//p' | head -1)"
BUILD_SHA="${BUILD_SHA:-$SHA}"
cat > "$DIST/latest.json" <<EOF
{
  "release": "$SHA",
  "build_sha": "$BUILD_SHA",
  "tarball": "$NAME.tar.gz",
  "tarball_sha256": "$(cut -d' ' -f1 "$DIST/SHA256SUMS" | head -1)",
  "binary_sha256": "$BIN_SHA",
  "arch": "$ARCH",
  "glibc_min": "${GLIBC/GLIBC_/}",
  "published_at": "$(date -u +%Y-%m-%dT%H:%M:%SZ)",
$(python3 - "$DIST/SHA256SUMS" "${ORDERED[@]}" <<'PY'
import json, subprocess, sys
sums = {}
for line in open(sys.argv[1]):
    h, f = line.split()
    sums[f] = h
tarballs, binaries = {}, {}
for b in sys.argv[2:]:
    m = int.from_bytes(open(b, "rb").read(20)[18:20], "little")
    arch = {0x3E: "linux-x86_64", 0xB7: "linux-aarch64"}[m]
    name = next(f for f in sums if f.startswith(f"mersennet-node-{arch}-") and not f.endswith("-latest.tar.gz"))
    tarballs[arch] = {"tarball": name, "tarball_sha256": sums[name]}
    binaries[arch] = subprocess.run(["sha256sum", b], capture_output=True, text=True).stdout.split()[0]
print('  "tarballs": ' + json.dumps(tarballs, indent=4).replace("\n", "\n  ") + ",")
print('  "binaries": ' + json.dumps(binaries, indent=4).replace("\n", "\n  "))
PY
)
}
EOF

echo "bundle: $DIST/$NAME.tar.gz"
echo "one-line installer: $DIST/install.sh (publish as downloads/install.sh); manifest: $DIST/latest.json"
echo "binary sha256: $BIN_SHA"
cat "$DIST/SHA256SUMS"
