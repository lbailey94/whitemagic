# Recover a project note offline

Use the [published WhiteMagic Gen3 v11.3.0 binary](https://github.com/lbailey94/whitemagic/releases/tag/v11.3.0)
to save, recall, back up, and restore one synthetic note. This walkthrough
uses Bash and GNU coreutils on Linux x86-64 with glibc 2.39 or later.

## Download and check the binary

While online, run this in Bash. The pinned SHA-256 identifies the executable
used in this walkthrough. See [release signature verification](../VERIFY.md#3-releases-signatures-sboms)
for an artifact provenance check.

```bash
demo_root=$(mktemp -d -t wm-recovery.XXXXXXXX)
(
  set -eu
  cd -- "$demo_root"
  curl -fL -o wm https://github.com/lbailey94/whitemagic/releases/download/v11.3.0/wm-linux-x86_64
  printf '%s  wm\n' 66d3c9397c64810597b796af69d0d52a2f83ad809bb8ff7723f3c3db6ab303a5 | sha256sum -c -
  chmod 700 wm
)
```

Continue after the checksum prints `wm: OK`.

## Save, reopen, and recover

On your own machine, disconnect from the network. On a shared or remote
Linux host with user namespaces enabled, keep the host connected and open an
isolated shell instead:

```bash
env demo_root="$demo_root" unshare --user --map-root-user --net bash
```

Inside that shell, check the network interfaces and routes:

```bash
ip -brief link
ip route show
ip -6 route show
```

A fresh namespace shows only loopback and empty route tables. Run the
following block in your offline shell. Every WhiteMagic command uses a path
in the new directory. The clean environment drops WhiteMagic settings
inherited from your shell.

```bash
env -i PATH="$PATH" LC_ALL=C bash -eu -s -- "$demo_root" <<'BASH'
cd -- "$1"
note='Community archive checkpoint: ask the library about scanner hours next week.'

./wm --version
./wm --store "$PWD/original" init --bare
./wm --store "$PWD/original" remember "$note"
./wm --store "$PWD/original" recall 'scanner hours' --limit 1 > original-recall.txt
grep -F -- "$note" original-recall.txt

# Each previous process has exited. Nothing else writes to this store.
./wm --store "$PWD/original" backup "$PWD/backup" --json

# Set the disposable source aside to simulate losing its normal path.
mv -- original original.saved
test ! -e original
./wm --store "$PWD/recovered" restore "$PWD/backup" --json
./wm --store "$PWD/recovered" recall 'scanner hours' --limit 1 > recovered-recall.txt
cmp original-recall.txt recovered-recall.txt
cat recovered-recall.txt
printf 'Recovered the same note and record ID from %s/recovered\n' "$PWD"
BASH
```

A successful restore prints `"sha256_verified": true`, and the final recall
prints the same record and note from the recovered store. The parked source
(`original.saved`), backup, restored store, and recall outputs are in
`$demo_root`. Run `exit` to leave the network namespace if you used one.

The result covers lexical recall across CLI processes and restoring a
closed, disposable store. Snapshot checksums detect mismatched bytes under
the backup manifest. Keep production writers stopped during a backup and
use backups from a trusted source.

If you share feedback, include your Linux distribution, architecture, time
to the recovered note, and any step where you needed help.
