# Semantic IR

A large tree cannot be walked or grepped on every question, and a bare repository cannot be checked out once per branch without crowding out chats. A small local model also loses the plot when the prompt is a pile of raw files.

The daemon compiles each Git blob once, remembers the tree as a compact manifest, and sends the model a role-sized view of that index. The bytes are the contract. The node turns them into text.

## DR-46. Blob-addressed compilation

The unit of compilation is the blob id, not a branch and not a path.

1. **No checkout.** A ref (`HEAD`, a branch, or a tag) is peeled to a tree with libgit2. The worktree is not touched. A bare repo owned by another user, such as `git:git`, is still opened when the path is one the config names. A question that names a file, and a `read` of that path, send the file through to its last line. The cut-off is 32,000 characters, and the result then names the next window. Root `AGENTS.md` and `.xmeshd.rules` stay out of automatic IR selection after DR-83 loads them, unless the prompt names the file. See [dr-83.md](dr-83.md). A symbol slice from the previous turn is not used as the file.
2. **Front-coded manifest.** The `(path, blob id)` list is sorted, stored as `XMT1` (shared path prefixes, then the raw id), and compressed with zstd. `ir_trees` keeps one row per tree id. The next request for that tree reads the row. A selected path is kept only when the manifest still names the same blob, and a blob that appears at more than one path contributes every path to the slice.
3. **Delta.** A later ref reuses any blob id already present in `ir_blobs`. Only an unseen id is parsed.
4. **Syntax.** Tree-sitter extracts Rust, C (`.c`, `.h`, `.cc`, `.cpp`, `.hpp`), and Python: name, kind, full span, signature span, a one-line skeleton, outgoing names, and whether the symbol is exported (`pub` in Rust, not `static` in C). Other text files are one file-level span, which is the same fallback the lexical index already uses. C++ is read with the C grammar, so templates are not recovered.
5. **Storage.** The protobuf `IrBlob` is zstd-compressed into `ir_blobs`. Postgres also builds a simple-text GIN index on the defined-name list. SQLite uses the same tables under WAL. The source bytes stay in Git.
6. **Bounded I/O.** A turn compiles at most eight matching blobs. A background pass then compiles at most sixteen further source blobs, two at a time. Bodies are read with one `git cat-file --batch` process per batch, or libgit2 when `git` is not on `PATH`. Blobs over 256 KiB are skipped. `target`, `node_modules`, `vendor`, `dist`, and `tmp` are not compiled unless the question names them.

## DR-47. Role slices

Before a code question is sent, the daemon builds an `IrContext` inside a character budget: 12,000 for a local model, 64,000 when the model id is a cloud or CLI provider. The seed is a symbol or path named in the question. The same file scores `1.0`, a direct include `0.9`, the same top directory `0.7`, anything else `0.2`.

| Depth | What is added |
| --- | --- |
| 0 | The seed. A coder sees the body. An architect or assistant sees the skeleton. |
| 1 | Names the seed mentions. Structs, enums, and typedefs keep their body. Functions stay a skeleton. |
| 2 | Types used by those structs, while the budget remains. A `*` or `&` in the skeleton is treated as a pointer and is not expanded. |

| Role | What the template shows |
| --- | --- |
| `assistant` | Paths and signatures |
| `architect` | Skeletons and the dependency names, no bodies |
| `coder` | `[CONTRACT_OUTLINES]` plus `[SOURCE_SLICES]` with `NNN \| ` coordinates |
| `reviewer` | Contracts and the call sites named by the question |

The wording is `patterns/coder.j2`, `patterns/architect.j2`, `patterns/reviewer.j2`, and `patterns/assistant.j2`. A file of the same name in `/etc/xmeshd/patterns` or `/etc/xmeshd/roles`, or `<family>_<role>.j2` for one model family, replaces the built-in text. Startup copies a missing default into `/etc/xmeshd/patterns` and leaves an edited file alone. The template is not HTML-escaped.

When this slice is non-empty it replaces the lexical file dump for that question. The coding preamble stays. A question that does not look like code keeps the previous retrieval path.

## DR-48. Transport and fence resolution

`POST /api/internal/ir` returns the zstd-compressed `IrContext` (`application/vnd.xmesh.ir`). A node with no checkout, which is the normal case for a public channel, asks the hub and renders the bytes locally. The model never sees the protobuf.

`op=range` returns plain text for one path, clamped to 150 lines. A `read` fence checks three places, in order: spans already attached to this channel, the chat worktree when one is checked out, then the blob in the Git object store (locally, or through the hub when this machine has no repo). A repeated fence in the same turn is not fetched again.

## DR-49. Hunk alignment

`git apply` is not attempted until each hunk's context and removed lines match the file. A leaked `NNN | ` prefix is stripped first. The search starts within 45 lines of the claimed line, then the whole file, then the whole file ignoring trailing whitespace. A unique match rewrites `@@`. Zero matches or more than one match reject the hunk and the apply does not run. A new file (`/dev/null`) is left as the model wrote it.

`git apply` treats a hunk with no trailing context as an edit at the end of the file, and a hunk with no leading context as an edit at the start. After the anchor matches, the aligner copies up to three surrounding file lines onto any missing edge, without crossing a neighbouring hunk. A mid-file insert that the model ended on the added line can then apply. The same alignment runs before Approve, patch review, debate apply, and sandbox `PATCH`.

During a debate, a candidate patch is aligned in memory against the tree. The next round's delta records either the alignment or the rejection. The bare repository is not written. Approve remains the only path that applies a diff.
