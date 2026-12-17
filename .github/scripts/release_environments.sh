#!/usr/bin/env bash
# Require another person's approval before any release job can publish.
#
#   .github/scripts/release_environments.sh                 # show the current reviewers
#   .github/scripts/release_environments.sh TEAM [OWNER/REPO]
#
# Run locally as a repository administrator with an authenticated GitHub CLI. With a
# team slug, the script shows the team's members beside the CODEOWNERS owners of
# .github/, asks for confirmation, makes that team the required reviewers of every
# publishing environment with self-review prevented, then reads the settings back.
# It keeps each environment's wait timer, deployment branch policy and admin bypass.
set -euo pipefail

environments=(container npm-cli npm-node pypi-native pypi-python)
team=${1:-}
repo=${2:-${GH_REPO:-struct-dot-ai/struct}}
owner=${repo%%/*}

show() {
  local environment=$1
  gh api "repos/$repo/environments/$environment" | jq -r --arg name "$environment" '
    ([.protection_rules[]? | select(.type == "required_reviewers")] | first) as $gate |
    "\($name): reviewers=\(
      [$gate.reviewers[]? | .reviewer.slug // .reviewer.login] | join(",") | if . == "" then "none" else . end
    ) prevent_self_review=\($gate.prevent_self_review // false) admin_bypass=\(.can_admins_bypass)"'
}

echo "Current publishing environments in $repo:"
for environment in "${environments[@]}"; do show "$environment"; done
if [[ -z "$team" ]]; then
  exit 0
fi

team_id=$(gh api "orgs/$owner/teams/$team" --jq .id)
echo
echo "Proposed reviewers: team $owner/$team (id $team_id), self-review prevented. Members:"
members=$(gh api --paginate "orgs/$owner/teams/$team/members" --jq '.[].login')
mapfile -t members <<< "$members"
[[ -n "${members[0]}" ]] || members=()
printf '  %s\n' "${members[@]}"
if [[ -f .github/CODEOWNERS ]]; then
  echo "CODEOWNERS owners of /.github/: $(awk '$1 == "/.github/" {$1 = ""; print}' .github/CODEOWNERS)"
fi
if (( ${#members[@]} < 2 )); then
  echo "The team needs at least two members, or nobody can approve their own release." >&2
  exit 1
fi
read -r -p "Apply to ${environments[*]}? [y/N] " answer || answer=
[[ "$answer" == y || "$answer" == Y ]] || { echo "Nothing changed."; exit 1; }

for environment in "${environments[@]}"; do
  current=$(gh api "repos/$repo/environments/$environment")
  jq -n --argjson current "$current" --argjson team "$team_id" '{
    wait_timer: ([$current.protection_rules[]? | select(.type == "wait_timer") | .wait_timer] | first // 0),
    prevent_self_review: true,
    reviewers: [{type: "Team", id: $team}],
    deployment_branch_policy: $current.deployment_branch_policy
  }' | gh api --method PUT "repos/$repo/environments/$environment" --input - > /dev/null
done

echo
echo "Read back:"
failed=0
for environment in "${environments[@]}"; do
  show "$environment"
  gh api "repos/$repo/environments/$environment" | jq -e --argjson team "$team_id" '
    any(.protection_rules[]?; .type == "required_reviewers" and .prevent_self_review == true and
      .reviewers == [.reviewers[] | select(.type == "Team" and .reviewer.id == $team)] and
      (.reviewers | length) == 1)' > /dev/null || { echo "  $environment does not match" >&2; failed=1; }
  gh api "repos/$repo/environments/$environment/deployment-branch-policies" \
    --jq '"  deployment policies: " + ([.branch_policies[] | "\(.type) \(.name)"] | join(", "))'
done
exit "$failed"
