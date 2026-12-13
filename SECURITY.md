# Security

## What this repo is

The client of Musora's translation service: a composite action and the `translate-sync` tool. It holds no keys, no
secrets and no private hosts. Its only credentials are the caller's GitHub OIDC token and the commit token the service
returns, both masked in logs.

## Why reading or copying it grants nothing

The service authenticates every call itself:

- Translation calls need a GitHub-signed OIDC token whose audience is the service URL and whose repository (owner id
  and name) is on the service's allowed list, or a service token.
- A commit token is minted only for an allowed repo's own `.github/workflows/translate-lang.yml` (`workflow_ref`),
  only for that same repo, with `contents: write`, valid one hour.
- A copy or fork of the action, or another repo running it, gets an OIDC token naming that repo, which is refused.
  Pull requests from forks get no OIDC token and are skipped.

The boundary is push access to an allowed repo. On `pull_request`, GitHub runs the workflow file from the pull
request's branch, so anyone who can push a branch to that repo can change the workflow and get its commit token. The
token is meant for people who can already push there. So a caller must keep its default branch protected against that
token (never list the musora-translate App as a ruleset bypass actor), and must not allow repos whose pushers it
doesn't trust.

## Supply chain

- `main` changes only by pull request: no direct pushes, force pushes or deletion; only admins can merge.
- Only admins can create, move or delete `v*` tags.
- The actions this action uses (`actions/checkout`, `actions/cache`) are pinned by full commit SHA, and the repo's own
  workflows must pin theirs.
- CI runs tests only, with a read-only token, no secrets, and no `pull_request_target`.
- Callers pin this action by full commit SHA, so a moved tag or a new commit never runs in their jobs until they
  change the pin in a reviewed pull request.

## Reporting a vulnerability

Please don't open a public issue. Use GitHub's private vulnerability reporting on this repository (Security →
Report a vulnerability), or contact Musora's engineering team.
