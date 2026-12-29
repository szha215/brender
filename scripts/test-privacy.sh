#!/usr/bin/env bash
set -euo pipefail

repo=$(mktemp -d)
trap 'find "$repo" -delete' EXIT
mkdir "$repo/scripts"
cp "$(dirname "$0")/check.sh" "$repo/scripts/"
cd "$repo"
git init -q
touch fixture
git add fixture

export BRENDER_PRIVATE_IDENTIFIERS=$'synthetic-one\n\nsynthetic-two'
cargo() { exit 42; }
export -f cargo

check_fixture() {
    local status=0 output
    printf '%s\n' "$2" > fixture
    output=$(scripts/check.sh 2>&1) || status=$?
    case $1 in
        allow) [[ $status == 42 && -z $output ]] ;;
        reject) [[ $status == 1 && $output == 'Privacy check failed. Check tracked files for personal paths and private identifiers.' ]] ;;
        internal) [[ $status == 1 && $output == 'Keep internal plans, task logs and benchmark artifacts in local/.' ]] ;;
        *) return 1 ;;
    esac
}

blob=$(git rev-parse :fixture)
for path in docs/benchmarks.md crates/a/benches/b.rs crates/a/src/local/mod.rs; do
    git update-index --add --cacheinfo 100644 "$blob" "$path"
done
check_fixture allow ''

for path in docs/task-log/nested/run.md docs/roadmap.md docs/benchmark-plan.md benchmarks/results/run.json \
    docs/ROADMAP.md docs/Task-Log/a.md docs/Benchmark-Plan.md Benchmarks/a.json \
    docs/task-log benchmarks local/run.json Local/run.json; do
    git update-index --add --cacheinfo 100644 "$blob" "$path"
    check_fixture internal ''
    git update-index --force-remove "$path"
done

check_fixture allow '"project_id": "example"'
check_fixture allow 'project_id: ProjectId,'
check_fixture allow 'bucket: String,'
check_fixture allow '/users/me'

for value in 'gs:'"//my-bucket" 's3:'"//my-bucket" 'projects/'"my-gcp-proj/locations/us" \
    '/Users/'"alice/foo" '/home/'"example" 'svc@proj.iam.'"gserviceaccount.com" \
    'example.a.run.'"app" 'example.appspot.'"com" 'synthetic-one' 'SYNTHETIC-TWO'; do
    check_fixture reject "$value"
done
for key in gcp_project gcp_project_id google_cloud_project google_cloud_project_id \
    gcs_bucket s3_bucket bucket_name aws_account_id organization_id org_id; do
    check_fixture reject "$key = \"example\""
done
