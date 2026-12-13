# translate-lang

A GitHub action that translates a repo's lang files through Musora's translation service (musora-translate,
`translate.musora.com`) and commits the result to the pull request's branch as `musora-translate[bot]`.

This repo is the client side only: the action and `translate-sync`, the tool it builds and runs. The service, its
prompts, glossary and keys are private. Reading or copying this code gives no access: the service checks every call
(see [SECURITY.md](SECURITY.md)).

## Use

Only repos the service allows can use it: a repo is added to musora-translate's `ALLOWED_REPOS`, and the
musora-translate GitHub App is installed on it. The workflow must be `.github/workflows/translate-lang.yml` (or
`.yaml`): the service gives a commit token to that workflow only.

```yaml
name: Translate lang files
on:
  pull_request:
    types: [opened, synchronize, reopened]
concurrency:
  group: translate-lang-${{ github.head_ref }}
  cancel-in-progress: false
permissions:
  contents: read
  id-token: write
jobs:
  translate:
    name: Translate lang/en
    runs-on: ubuntu-latest
    steps:
      - uses: railroadmedia/translate-lang@<full commit sha> # v1
        with:
          app: musora-platform-backend
          source: lang/en
          target: lang/{locale}
          format: laravel-php
```

**Pin the action by its full commit SHA** (with the tag as a comment), never `@v1` or `@main`: then moving a tag
can't change what runs in your repo, and every update is a reviewed change to your workflow. Keep the permissions to
`contents: read` and `id-token: write`, and the trigger to `pull_request`.

| Input | Meaning | Default |
|---|---|---|
| `app` | The app's name in the service: the caller repo's name in lowercase (an OIDC caller may use only its own) | required |
| `source` | The English lang directory (`lang/en`), or one file (`locales/en.json`) | required |
| `target` | The translated directory or file, with `{locale}` (`lang/{locale}`, `locales/{locale}.json`) | required |
| `locales` | Space-separated `<locale in target>=<service lang>` pairs | `es=es-419` |
| `format` | `laravel-php` (Laravel lang arrays) or `json` | required |
| `url` | The service | `https://translate.musora.com` |
| `instrument` | The glossary's instrument (`all`, `drums`, `piano`, `guitar`, `voice`, `bass`) | `all` |
| `timeout` | Seconds to wait for pending strings; the rest stay English until the next run | `900` |

What it does: it skips (in seconds) unless the pushed commits change `source`, on any event but `pull_request`, on a
fork's pull request (no OIDC token), and on its own commit. Otherwise it gets a one-hour commit token for the calling
repo from the service, checks out the branch, builds `translate-sync` (cached), sends the English to the service,
waits for the translations, writes the target files, checks them against the source, and commits and pushes them.
Strings still pending at the timeout stay in English until the next run.

## translate-sync

```
translate-sync sync --url <service> --app <app> --source lang/en --target 'lang/{locale}' --locale es=es-419 \
  --format laravel-php|json [--instrument all] [--timeout 900]
translate-sync check --source lang/en --target 'lang/{locale}' --locale es=es-419 --format laravel-php|json
```

`sync` needs `TRANSLATE_TOKEN` (a GitHub OIDC token or a service token); `check` is the offline parity check. A
Laravel lang file is read through `php`. Build and test with `cargo test --locked`.

## Releases

Changes reach `main` only by pull request. A release is an annotated tag (`v1`) on a `main` commit; only admins can
create or move `v*` tags. Callers then move their pinned SHA in a pull request of their own.
