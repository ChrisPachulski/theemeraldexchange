#!/usr/bin/env bash
# Tests that every file the Rust sources embed at compile time is inside what
# the Dockerfiles copy into their compile stage.
#
# The five Dockerfiles compile from two lines: `COPY Cargo.toml Cargo.lock
# LICENSE ./` and `COPY crates ./crates`. CI compiles the binaries that ship
# with the whole repository mounted (scripts/ci-build-binaries.sh), so an
# include_str!("../../../README.md") compiles in CI and fails only where an
# image compiles for itself: the NAS fallback and a tagged release.
# sidecar-images.yml caught that by compiling four images on every change
# under crates/. It now runs when a Dockerfile, a manifest or a build script
# changes, and this test covers a source change in about a second.
#
# Checked: include_str!, include_bytes! and include! in crates/**/*.rs whose
# argument is a string, or concat!("<path prefix>", ...). An include of
# OUT_DIR is the crate's own build output. Any other form fails here, so that
# a new one is looked at once and taught to this test. build.rs files are not
# read: a build script changing starts sidecar-images.yml.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/.." && pwd)"
fail() { echo "FAIL: $*" >&2; exit 1; }

check() {
  python3 -B - "$1" <<'PY'
import os, re, sys

root = sys.argv[1]
DOCKERFILES = ["Dockerfile", "crates/iptv/Dockerfile", "crates/media-core/Dockerfile",
               "crates/recommender/Dockerfile", "crates/transcoder/Dockerfile"]
COPY_LINES = ["COPY Cargo.toml Cargo.lock LICENSE ./", "COPY crates ./crates"]
COPIED_FILES = {"Cargo.toml", "Cargo.lock", "LICENSE"}
# What must start sidecar-images.yml, because this test does not cover it.
WORKFLOW_PATHS = ['"Dockerfile"', '"crates/*/Dockerfile"', '".dockerignore"', '"Cargo.toml"',
                  '"Cargo.lock"', '"LICENSE"', '"crates/*/Cargo.toml"', '"crates/**/build.rs"']
# Compiled into no image: no binary a Dockerfile builds depends on these.
NOT_IN_AN_IMAGE = {"crates/pin-staleness/src/main.rs"}

problems = []
for d in DOCKERFILES:
    lines = open(os.path.join(root, d), encoding="utf-8").read().split("\n")
    for want in COPY_LINES:
        if want not in lines:
            problems.append("%s: no line '%s'. Its compile stage copies something else now: update COPY_LINES and COPIED_FILES in this test." % (d, want))
workflow = open(os.path.join(root, ".github/workflows/sidecar-images.yml"), encoding="utf-8").read()
for want in WORKFLOW_PATHS:
    if "      - %s\n" % want not in workflow:
        problems.append(".github/workflows/sidecar-images.yml: %s is no longer in paths:, and nothing else checks it." % want)

MACRO = re.compile(r'\b(include_str|include_bytes|include)!\s*\(\s*')
PATH = re.compile(r'(concat!\s*\(\s*)?"([^"\\]*)"')
OUT_DIR = re.compile(r'concat!\s*\(\s*env!\s*\(\s*"OUT_DIR"\s*\)')
checked = 0
for base, dirs, files in os.walk(os.path.join(root, "crates")):
    dirs[:] = sorted(d for d in dirs if d != "target")
    for name in sorted(files):
        if not name.endswith(".rs") or name == "build.rs":
            continue
        path = os.path.join(base, name)
        rel = os.path.relpath(path, root)
        source = open(path, encoding="utf-8").read()
        for m in MACRO.finditer(source):
            rest = source[m.end():m.end() + 300]
            where = "%s:%d" % (rel, source.count("\n", 0, m.start()) + 1)
            if OUT_DIR.match(rest):
                continue
            found = PATH.match(rest)
            if not found:
                problems.append("%s: %s!(...) with an argument this test cannot read. Teach scripts/test-image-copy-set.sh the form." % (where, m.group(1)))
                continue
            checked += 1
            target = os.path.relpath(os.path.normpath(os.path.join(os.path.dirname(path), found.group(2))), root)
            inside = target in COPIED_FILES or target == "crates" or target.startswith("crates" + os.sep)
            if not inside and rel not in NOT_IN_AN_IMAGE:
                problems.append("%s: embeds %s, which no Dockerfile copies into its compile stage (only Cargo.toml, Cargo.lock, LICENSE and crates/). "
                                "The image's own build would fail. Move the file under crates/, or add it to the COPY lines of every Dockerfile and to this test." % (where, target))
for p in problems:
    print(p)
if problems:
    sys.exit(1)
print("ok: %d embedded paths, all inside the image compile stage" % checked)
PY
}

# 1. The repository as it is.
out="$(check "$root")" || fail "$out"
grep -Eq '^ok: [1-9][0-9]* embedded paths' <<<"$out" || fail "nothing was checked: $out"

# 2. A copy with one bad source file of each kind must be refused, naming it.
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/.github/workflows" "$work/crates/x/src"
cp "$root/.github/workflows/sidecar-images.yml" "$work/.github/workflows/"
cp "$root/Dockerfile" "$work/"
for c in iptv media-core recommender transcoder; do
  mkdir -p "$work/crates/$c"
  cp "$root/crates/$c/Dockerfile" "$work/crates/$c/"
done
printf 'const A: &str = include_str!("fixture.json");\n' > "$work/crates/x/src/lib.rs"
check "$work" >/dev/null || fail "a file beside the source must be accepted"

printf 'const A: &str = include_str!("../../../README.md");\n' > "$work/crates/x/src/lib.rs"
out="$(check "$work")" && fail "an embedded file outside crates/ must be refused"
grep -q 'crates/x/src/lib.rs:1: embeds README.md' <<<"$out" || fail "the refusal must name the file and line: $out"

printf 'const A: &[u8] = include_bytes!(concat!("../../../docs/", "a.bin"));\n' > "$work/crates/x/src/lib.rs"
out="$(check "$work")" && fail "a concat! prefix outside crates/ must be refused"
grep -q 'embeds docs' <<<"$out" || fail "the refusal must name the prefix: $out"

printf 'const A: &str = include_str!(env!("SOMEWHERE"));\n' > "$work/crates/x/src/lib.rs"
out="$(check "$work")" && fail "an argument the test cannot read must be refused"
grep -q 'cannot read' <<<"$out" || fail "unexpected message: $out"

printf 'include!(concat!(env!("OUT_DIR"), "/gen.rs"));\nconst B: &str = include_str!("../../../Cargo.toml");\n' > "$work/crates/x/src/lib.rs"
check "$work" >/dev/null || fail "OUT_DIR and the copied manifests must be accepted"

# 3. The Dockerfile and workflow lines the check stands on.
sed -i.bak 's|^COPY crates ./crates$|COPY crates/iptv ./crates/iptv|' "$work/crates/iptv/Dockerfile"
out="$(check "$work")" && fail "a changed COPY line must be refused"
grep -q "crates/iptv/Dockerfile: no line 'COPY crates ./crates'" <<<"$out" || fail "unexpected message: $out"
cp "$root/crates/iptv/Dockerfile" "$work/crates/iptv/Dockerfile"
grep -v '"crates/\*\*/build.rs"' "$root/.github/workflows/sidecar-images.yml" > "$work/.github/workflows/sidecar-images.yml"
out="$(check "$work")" && fail "a path dropped from sidecar-images.yml must be refused"
grep -q 'build.rs" is no longer in paths' <<<"$out" || fail "unexpected message: $out"

echo "ok: image-copy-set"
