#!/bin/bash
# Replace ToasterTalk 2.0.0 muffins with 2.0.1 muffins, in two steps.
#
#   scripts/convert-muffins-2.0.0-to-2.0.1.sh read [OPTION...]   # while 2.0.0 is running
#   (install 2.0.1 and restart the server)
#   scripts/convert-muffins-2.0.0-to-2.0.1.sh bake [OPTION...]
#
# read copies every muffin to a backup beside the muffin directory, and lists the newest
# muffin of each room and seat that the server accepts. bake removes the old files and
# bakes a replacement for each listed one. Safe to run again after a failure.
#
# Options go to every toaster-talk-cli call, for example --socket PATH.
# Set MUFFIN_DIR for another muffin directory, and CLI for another toaster-talk-cli.
set -euo pipefail

fail() { echo "$*" >&2; exit 1; }

[ "$(id -u)" -ne 0 ] || fail "Run this without sudo, or root will own the muffins."
case ${1-} in
    read | bake) ;;
    *) fail "usage: $0 read|bake [toaster-talk-cli option...]" ;;
esac

MUFFIN_DIR=${MUFFIN_DIR:-$HOME/.toaster-talk/muffins}
[ -d "$MUFFIN_DIR" ] || fail "$MUFFIN_DIR does not exist."

exec python3 -I - "${CLI:-toaster-talk-cli}" "${MUFFIN_DIR%/}" "$@" <<'PY'
import base64, filecmp, json, os, re, shutil, subprocess, sys, time

cli, muffin_dir, step, *options = sys.argv[1:]
backup = muffin_dir + ".2.0.0.bak"
listing = os.path.join(backup, "convert.json")
moved = os.path.join(backup, "moved")
baked = os.path.join(backup, "baked")


def run(*args):
    return subprocess.run([cli, *options, "--muffin-dir", muffin_dir, *args],
                          capture_output=True, text=True, stdin=subprocess.DEVNULL)


def muffins(root):
    for folder, _, names in os.walk(root):
        for name in sorted(names):
            if name.endswith(".mfn"):
                yield os.path.relpath(os.path.join(folder, name), root)


def old_fields(path):
    """The fields of a muffin in the 2.0.0 layout, or None for anything else."""
    try:
        with open(path, encoding="ascii") as f:
            text = f.read().strip()
        data = base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))[:-64]
        texts, at = [], 13
        for _ in range(3):
            end = at + 1 + data[at]
            texts.append(data[at + 1:end].decode())
            if end > len(data):
                return None
            at = end
    except (ValueError, IndexError):
        return None
    room, seat, description = texts
    if data[0] == 0 or at != len(data) or not room:
        return None
    return {"baked_at": int.from_bytes(data[1:7], "big"),
            "expires": int.from_bytes(data[7:13], "big"),
            "room": room, "seat": seat, "description": description}


def label(m):
    return f"{m['room']} / {m['seat']}" if m["seat"] else f"{m['room']} (room muffin)"


def days_left(m):
    return int((m["expires"] - time.time() * 1000) // 86_400_000)


def read():
    if os.path.exists(listing):
        sys.exit(f"{listing} already exists, so read has run. Run bake.")
    found = list(muffins(muffin_dir))
    if not found:
        sys.exit(f"No muffins in {muffin_dir}.")
    os.makedirs(backup, mode=0o700, exist_ok=True)
    newest = {}
    for name in found:
        copy = os.path.join(backup, name)
        os.makedirs(os.path.dirname(copy), mode=0o700, exist_ok=True)
        shutil.copy2(os.path.join(muffin_dir, name), copy)
        m = old_fields(copy)
        if m is None:
            print(f"Skipped {name}: not a 2.0.0 muffin.")
            continue
        stem, _, number = os.path.basename(name)[:-len(".mfn")].partition(".")
        m.update(file=name, stem=stem)
        age = (m["baked_at"], int(number) if re.fullmatch("[0-9]+", number) else 0)
        key = (m["room"], m["seat"])
        if key not in newest or age > newest[key][0]:
            newest[key] = (age, m)

    accepted = []
    for _, m in sorted(newest.values(), key=lambda v: (v[1]["room"], v[1]["seat"])):
        result = run("inspect", os.path.join(backup, m["file"]))
        verdict = result.stdout.partition("\n")[0]
        if result.returncode != 0 or "UNVERIFIED" in verdict:
            sys.exit(f"Could not check {m['file']}: {verdict or result.stderr.strip()}\n"
                     "read needs the 2.0.0 server running and the 2.0.0 CLI installed.")
        if verdict != "Muffin accepted by the server":
            print(f"Skipped {label(m)}: {verdict.removeprefix('Muffin ')}")
        elif m["expires"] and days_left(m) < 1:
            print(f"Skipped {label(m)}: less than a day left. Bake it by hand.")
        else:
            accepted.append(m)

    with open(listing + ".new", "w") as f:
        json.dump({"files": found, "accepted": accepted}, f, indent=1)
    os.replace(listing + ".new", listing)
    print(f"Copied {len(found)} muffins to {backup}; {len(accepted)} will be baked again.")
    print("Next: install 2.0.1, restart the server, then run bake.")


def bake():
    if not os.path.exists(listing):
        sys.exit(f"{listing} not found. Run read first.")
    with open(listing) as f:
        lists = json.load(f)

    # Nothing is removed until the new CLI and a server are there to replace it.
    if lists["accepted"]:
        old = os.path.join(backup, lists["accepted"][0]["file"])
        if "is not a muffin" not in run("inspect", old).stderr:
            sys.exit("The installed CLI still reads 2.0.0 muffins. Install 2.0.1 first.")
    result = run("lsrm")
    if result.returncode != 0:
        sys.exit(f"No server to bake with: {result.stderr.strip()}")

    if not os.path.exists(moved):
        for name in lists["files"]:
            current, copy = os.path.join(muffin_dir, name), os.path.join(backup, name)
            if not os.path.exists(current):
                continue
            if filecmp.cmp(current, copy, shallow=False):
                os.remove(current)
            else:
                print(f"Kept {name}: it changed since read.")
        open(moved, "w").close()

    done = set()
    if os.path.exists(baked):
        with open(baked) as f:
            done = set(f.read().splitlines())
    failed = 0
    for m in lists["accepted"]:
        key = json.dumps([m["room"], m["seat"]])
        if key in done:
            continue
        args = ["addmb" if m["seat"] else "bake", f"--file={m['stem']}"]
        if m["expires"]:
            days = days_left(m)
            if days < 1:
                print(f"Skipped {label(m)}: less than a day left. Bake it by hand.")
                continue
            args.append(f"--ttl={days}")
        if m["description"]:
            args.append(f"--desc={m['description']}")
        args += ["--", m["room"]] + ([m["seat"]] if m["seat"] else [])
        result = run(*args)
        sys.stdout.write(result.stdout)
        if result.returncode == 0:
            with open(baked, "a") as f:
                f.write(key + "\n")
        else:
            failed += 1
            print(f"Not baked: {label(m)}: {result.stderr.strip()}")
    if failed:
        sys.exit(f"{failed} not baked. Fix the cause and run bake again.")
    print(f"Done. The old muffins are in {backup}.")


read() if step == "read" else bake()
PY
