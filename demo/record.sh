#!/usr/bin/env bash
# Records the scenes: demo/record.sh SCENE...
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
for scene in "$@"; do asciinema rec --quiet --overwrite --cols 118 --rows 26 -c "bash $here/scene.sh $scene" ~/demo/"$scene.cast"; done
