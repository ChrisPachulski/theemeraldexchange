// docker-bake.hcl — CI builds the five service images from prebuilt binaries.
//
// scripts/ci-build-binaries.sh compiles the binaries once into prebuilt/;
// each target here only assembles the runtime image around its binary
// (BIN_SOURCE=prebuilt), so the five builds run side by side and take seconds
// once the runtime layers are cached. The NAS fallback and the tagged release
// workflow do not use this file: they build each Dockerfile with its default
// BIN_SOURCE=builder.
//
//   LOCAL_TAGS=true docker buildx bake    all five, backend + recommender also
//                                         tagged :ci for the boot checks
//   docker buildx bake --push             all five, to BASE-<service>:main and :SHA_TAG
//
// Layer cache lives in the registry (CACHE_BASE-<service>:buildcache), not in
// the 10 GB Actions cache, which is left to cargo. CACHE_WRITE=true only on
// main pushes; PRs read it. A failed cache export never fails the push.

variable "BASE" { default = "theemeraldexchange" }
variable "SHA_TAG" { default = "sha-dev" }
variable "EEX_RELEASE" { default = "dev" }
variable "CACHE_BASE" { default = "" }
variable "CACHE_WRITE" { default = "false" }
// Also tag backend and recommender <name>:ci for the local boot checks. Never
// together with --push: a push sends EVERY tag, and one without a registry goes
// to docker.io, is denied, and fails the push of all five.
variable "LOCAL_TAGS" { default = "false" }

function "tags" {
  params = [svc]
  result = ["${BASE}-${svc}:main", "${BASE}-${svc}:${SHA_TAG}"]
}
function "local_tag" {
  params = [svc]
  result = LOCAL_TAGS == "true" ? ["theemeraldexchange-${svc}:ci"] : []
}
function "cache_from" {
  params = [svc]
  result = CACHE_BASE != "" ? ["type=registry,ref=${CACHE_BASE}-${svc}:buildcache"] : []
}
function "cache_to" {
  params = [svc]
  result = CACHE_BASE != "" && CACHE_WRITE == "true" ? ["type=registry,ref=${CACHE_BASE}-${svc}:buildcache,mode=max,ignore-error=true"] : []
}

target "_common" {
  context = "."
  args    = { BIN_SOURCE = "prebuilt" }
}

target "backend" {
  inherits   = ["_common"]
  dockerfile = "Dockerfile"
  args       = { EEX_RELEASE = EEX_RELEASE }
  tags       = concat(local_tag("backend"), tags("backend"))
  cache-from = cache_from("backend")
  cache-to   = cache_to("backend")
}

target "media-core" {
  inherits   = ["_common"]
  dockerfile = "crates/media-core/Dockerfile"
  tags       = tags("media-core")
  cache-from = cache_from("media-core")
  cache-to   = cache_to("media-core")
}

target "iptv" {
  inherits   = ["_common"]
  dockerfile = "crates/iptv/Dockerfile"
  tags       = tags("iptv")
  cache-from = cache_from("iptv")
  cache-to   = cache_to("iptv")
}

target "transcoder" {
  inherits   = ["_common"]
  dockerfile = "crates/transcoder/Dockerfile"
  tags       = tags("transcoder")
  cache-from = cache_from("transcoder")
  cache-to   = cache_to("transcoder")
}

target "recommender" {
  inherits   = ["_common"]
  dockerfile = "crates/recommender/Dockerfile"
  tags       = concat(local_tag("recommender"), tags("recommender"))
  cache-from = cache_from("recommender")
  cache-to   = cache_to("recommender")
}

group "default" {
  targets = ["backend", "media-core", "iptv", "transcoder", "recommender"]
}
