#!/usr/bin/env bash
# Print the client checks for this change as GitHub step outputs. A shallow
# checkout might lack the base of a multi-commit push. Run all checks then.
set -euo pipefail

base=${1:-}
all=0
if [[ "$base" =~ ^[a-f0-9]{40}$ ]] && git cat-file -e "$base^{commit}" 2>/dev/null; then
  paths=$(git diff --name-only --no-renames "$base" HEAD)
else
  all=1
  paths=''
fi

check() {
  local key=$1 pattern=$2
  if (( all )) || grep -Eq "^($pattern|scripts/ci-client-scope\.sh|\.github/workflows/(e2e-integration|ci)\.yml)" <<<"$paths"; then
    echo "$key=true"
  else
    echo "$key=false"
  fi
}

routes='crates/(emerald-contracts/|gateway/tests/security_matrix/)'
check roku "clients/roku/|$routes"
check android "clients/android/|$routes|tests/e2e/helpers/integrationServer"
check family 'tools/family-filter/'
check tv 'clients/(androidtv|chromecast|shared|test|tizen|webos)/|src/(tv/|components/(media|nav|player|tv)/|lib/api/)|tests/tv/|scripts/build-(clients|tv-demo)|vite.config.tv|crates/(gateway/src/proxy/|auth/src/csrf|iptv/src/routes)'
check repair 'rig/|src/(components/media/|lib/(api/media|watchOrder|hooks/useMediaLibrary))|crates/(gateway/src/proxy/media|media-core/src/routes/(stream|watch)|transcoder/src/(session|routes|plan))'
