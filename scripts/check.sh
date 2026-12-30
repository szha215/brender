#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

internal=$(git ls-files -- ':(icase)docs/task-log' ':(icase)docs/roadmap.md' \
    ':(icase)docs/benchmark-plan.md' ':(icase)benchmarks' ':(icase)local')
if [[ -n $internal ]]; then
    echo 'Keep internal plans, task logs and benchmark artifacts in local/.' >&2
    exit 1
fi

reject_matches() {
    if git grep -q "$@" --; then
        echo 'Privacy check failed. Check tracked files for personal paths and private identifiers.' >&2
        exit 1
    else
        [[ $? == 1 ]] || exit 2
    fi
}

reject_matches -E -e '/(Users|home)/[[:alnum:]_.-]+'
reject_matches -iE \
    -e '(gs|s3)://|(^|[^[:alnum:]_])(projects|organizations)/[[:alnum:]][[:alnum:]_-]*' \
    -e 'iam\.gserviceaccount\.com|\.run\.app|\.appspot\.com' \
    -e "((gcp|google_cloud)_project_id|aws_account_id|project([_-]?name|-?id)?|(org(anization)?|bucket)[_-]?(id|name)?)[\"']?[[:space:]]*[:=][[:space:]]*[\"'][^\"']"
patterns=()
while IFS= read -r identifier; do
    [[ $identifier =~ [^[:space:]] ]] && patterns+=(-e "$identifier")
done < <(printf '%s\n' "${BRENDER_PRIVATE_IDENTIFIERS:-}")
if (( ${#patterns[@]} )); then
    reject_matches -iF "${patterns[@]}"
fi

cargo --locked xtask check-no-comments
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
reuse lint
cargo deny check
