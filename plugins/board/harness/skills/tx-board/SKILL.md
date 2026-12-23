---
name: tx-board
description: Use when asked to show, filter or group a repository's GitHub issues in the terminal — opens `tx board` on a GitHub issue search, with columns by any field.
---

# GitHub issue boards (`tx board`)

`tx board` draws the issues of a checkout's GitHub repository. Two words shape it:

- `--query '<Q>'`: which issues, as a GitHub issue search: `is:open label:bug -linked:pr`. Start with
  `is:open` unless closed issues are wanted. Write dates out (`updated:<2026-12-01`), never `@today`.
- `--by <field>`: one column per value of the field. Left out: Backlog, In progress, Done. Columns
  without issues are not drawn, so the query also decides which columns there are.

Without either it is the plain board, which the user also has on prefix+b.

## Opening one

1. `tx board fields --cwd <checkout>` lists what `<Q>` and `--by` can name in this repository, with
   counts. Take label names from it; do not guess them. Those marked "not used yet" find nothing.
2. Check the view: `tx board --cwd <checkout> --query '<Q>' --by <field> --snapshot` prints it as
   text, and says on stderr when GitHub would misread the query. Fix that before going on.
3. Open it as a program, named after what it shows, and tell the user the name (prefix+t finds it):

   ```bash
   tx process open open-bugs-by-area --kind board --tag <scope> --cwd <checkout> -- \
     tx board --query 'is:open label:bug' --by area
   ```

`<checkout>` is the project the user means: "here" is the directory of the pane they are looking at.
For a repository without a checkout, pass `--repo OWNER/NAME` to `tx board`.

- Open one board unless several are asked for: in it, `/` changes the query and `b` the columns.
- To change a board you opened, `tx process close <name>` and open it again under the same name.
- A question about the issues ("how many bugs are open?") needs no board: answer from step 1 or 2.
