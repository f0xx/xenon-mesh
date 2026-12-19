# Gitea

Gitea can sit beside the hub as the place people browse, review, and push. `xmeshd` stays the coding daemon. It reads Git trees. It does not become the forge.

## DR-43. What stays separate

| Concern | Owner |
| --- | --- |
| Users, issues, pull requests, and the web forge | Gitea |
| Bare repositories the daemon indexes and reads | `git.bare_repos_root` |
| Working trees a node edits | `git.project_roots` |
| Chat, diffs, approve, and model calls | `xmeshd` |

A token for the forge API lives in the daemon environment, named by config. It is not written to this repository, to example YAML, or to the chat transcript.

## DR-44. Suggested integration

1. Keep the bare repositories as the read source. A push that updates a bare repo can call the existing `post-receive` path, `POST /api/internal/reindex?namespace=`, so the channel index follows the forge.
2. Add an optional `gitea.api_url` and `gitea.token_env`. Empty means the daemon does not call the forge.
3. A read-only lookup can fetch one pull request diff or one issue and place it in the prompt, the same way a calendar feed is fetched. The model still proposes a diff. Approve still applies that diff to the selected branch.
4. Opening or commenting on a pull request is an audited action, like `task.execute`. The chat does not get a raw API token and does not push unless a named pipeline says so.
5. The UI can link a channel to `owner/repo` on the forge. The link is a label. The bytes the model reads still come from the bare repo or the local checkout.

## SPEC. First slice

- Config keys only, both empty by default.
- One read: pull-request diff by number, refused when the token env is unset.
- The reindex hook stays the write path from Git into the index.
- No forge password, database password, or API token in Git.

Until that slice exists, the forge and the daemon share the repositories and nothing else. Operators point `git.bare_repos_root` at the tree the forge updates, and they keep forge credentials outside the repo.
