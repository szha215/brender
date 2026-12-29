#!/usr/bin/env bash
set -euo pipefail

fail() {
    echo "$1" >&2
    exit 1
}

[[ $# == 2 && $1 =~ ^[1-9][0-9]*$ && $2 =~ ^[0-9a-f]{40}$ ]] ||
    fail 'Usage after independent review: scripts/land-pr.sh PR_NUMBER REVIEWED_HEAD_SHA'
pr=$1
reviewed=$2
identity='szha215 <22164048+szha215@users.noreply.github.com>'
cd "$(git rev-parse --show-toplevel)"
[[ $(git branch --show-current) == main ]] || fail 'Run from the main worktree.'
remote=$(git remote get-url --push --all origin)
[[ $remote =~ ^(https://github\.com/|git@github\.com:|ssh://git@github\.com/)szha215/brender(\.git)?$ ]] ||
    fail 'Unexpected push destination.'
base=$(git rev-parse HEAD)
status=$(git status --porcelain)
[[ -z $status ]] || fail 'Working tree must be clean.'
for role in AUTHOR COMMITTER; do
    ident=$(git var "GIT_${role}_IDENT")
    [[ ${ident% * *} == "$identity" ]] || fail "Wrong Git $role identity."
done

check_pr() {
    gh pr view "$pr" --repo szha215/brender \
        --json state,isDraft,baseRefName,baseRefOid,headRefOid,reviewDecision,statusCheckRollup |
        jq -e --arg base "$base" --arg head "$reviewed" '
            .state == "OPEN" and (.isDraft == false) and .baseRefName == "main" and
            .baseRefOid == $base and .headRefOid == $head and
            (.reviewDecision == null or .reviewDecision == "" or .reviewDecision == "APPROVED") and
            any(.statusCheckRollup[]; .workflowName == "CI" and .name == "check") and
            all(.statusCheckRollup[];
                if .__typename == "CheckRun" then
                    .status == "COMPLETED" and .conclusion == "SUCCESS"
                else .state == "SUCCESS" end)
        ' >/dev/null || fail 'PR head, base, review or checks do not permit landing.'
}

check_pr
git fetch --no-tags origin "refs/pull/$pr/head"
[[ $(git rev-parse FETCH_HEAD) == "$reviewed" ]] || fail 'PR changed since review.'
git merge-base --is-ancestor "$base" "$reviewed" || fail 'Update the PR with current main first.'
range="$base..$reviewed"
identities=$(git log --format='%an <%ae>%n%cn <%ce>' "$range" | sort -u)
[[ $identities == "$identity" ]] || fail 'Unexpected commit identity.'
trailers=$(git log --format=%H -i -E --grep='co-authored-by:|generated[ -]with' "$range")
[[ -z $trailers ]] || fail 'Forbidden commit attribution.'

git merge --no-ff --no-commit "$reviewed"
trap 'git merge --abort' EXIT
scripts/check.sh
git diff --quiet
[[ $(git write-tree) == "$(git rev-parse "$reviewed^{tree}")" ]] || fail 'Merge tree differs from review.'
check_pr
remote_main=$(git ls-remote --exit-code origin refs/heads/main)
[[ ${remote_main%%[[:space:]]*} == "$base" ]] || fail 'Remote main moved.'
git commit -m "Merge pull request #$pr"
trap - EXIT
[[ $(git log -1 --format='%P') == "$base $reviewed" ]] || fail 'Unexpected merge parents.'
[[ $(git log -1 --format='%an <%ae> / %cn <%ce>') == "$identity / $identity" ]] ||
    fail 'Unexpected merge identity.'
[[ $(git rev-parse 'HEAD^{tree}') == "$(git rev-parse "$reviewed^{tree}")" ]] || fail 'Merge changed.'
git push origin HEAD:refs/heads/main
