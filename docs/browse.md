# `browse` — design and HTTP contract (Milestone 3)

`browse name` opens a data grid in the browser. This document is the contract
between the Rust server (`src/browse.rs`) and the page (`src/browse_page.html`).

## Decisions (Drew, Dec 2026)

- **What it opens.** Like `from`, a variable holding a list of records wins
  over a table. A **table** opens **editable**; a **list** (query result)
  opens **read-only**, since edits would have nowhere to go.
- **Edits.** On a table: edit a cell, add a row, delete a row. Each change is
  its own SQLite transaction, through the same path as `update` / `insert` /
  `delete` (rows targeted by rowid).
- **Blocking.** `browse` is a statement. It prints the URL, tries to open the
  browser, and **waits** until the user clicks **Done** in the page or presses
  **Enter** in the terminal. Then the next line runs and sees the edits.
- **Empty cell = null.** Clearing a cell stores `null`.
- **Typing.** The page always sends what the user typed as a **string** (or
  `null` for an empty cell). The server converts it by the column's declared
  SQLite type:
  - type contains `INT` → whole number (`"42"`); anything else is rejected
    with `"'age' needs a whole number"`;
  - type contains `REAL`, `FLOA`, or `DOUB` → number (`"3.5"`, `"3"`);
    otherwise rejected (`"'balance' needs a number"`);
  - type contains `NUM` or `DEC` → whole number if it parses, else number,
    else rejected;
  - anything else (TEXT, none, …) → the string as typed.
  - `null` or `""` → NULL, for every type.

## Server

- Binds **127.0.0.1** on a random free port. Never another interface.
- Generates a random **token** per `browse`. The URL is
  `http://127.0.0.1:PORT/?t=TOKEN`. Every `/api/*` request must carry header
  `X-Foxy-Token: TOKEN`, or it gets `403`. (Stops other sites in the user's
  browser from calling the API.)
- Prints: `browse: http://127.0.0.1:PORT/?t=TOKEN  (click Done in the page or press Enter here to continue)`
- Opens the browser with the OS opener (`xdg-open` / `open` / `cmd /c start`)
  unless the env var `FOXY_NO_BROWSER` is set. A failure to open is not an error.

## Endpoints

All bodies are JSON (`Content-Type: application/json`). Values are JSON
`null`, numbers, strings, or booleans (bools only appear in read-only lists).

### `GET /?t=TOKEN`
Returns the page (`text/html`), the contents of `src/browse_page.html`
embedded with `include_str!`. The page itself needs no token check; it reads
`t` from its own URL.

### `GET /api/data`
```json
{
  "name": "customers",
  "editable": true,
  "columns": [ { "name": "name", "type": "TEXT" }, { "name": "age", "type": "INTEGER" } ],
  "rows": [ { "id": 1, "values": ["Ann", 34] }, { "id": 2, "values": ["Bo", null] } ]
}
```
- `type` is the declared SQLite type for tables (`"any"` if none), or the Foxy
  types seen for lists (e.g. `"int|float"`, same rules as `describe`).
- `id` is the SQLite rowid for tables, and `null` for lists.
- Column order is the table's order (or first-seen field order for lists).

### `POST /api/update`
Request `{ "id": 2, "column": "age", "value": "17" }`
Success `{ "ok": true, "value": 17 }` — `value` is what was actually stored.
Failure `{ "ok": false, "error": "'age' needs a whole number" }`

### `POST /api/insert`
Request `{ "values": { "name": "Fay", "age": "40" } }` — omitted columns get
their default (usually null).
Success `{ "ok": true, "row": { "id": 7, "values": ["Fay", 40] } }`

### `POST /api/delete`
Request `{ "id": 7 }` → `{ "ok": true }`

### `POST /api/close`
→ `{ "ok": true }`, then `browse` returns and the script continues.

### Errors
- Any write on a read-only browse → `{ "ok": false, "error": "this grid is read-only (a query result, not a table)" }`
- Unknown column, missing row, SQLite constraint failure → `{ "ok": false, "error": "…" }` with a clear message.
- Bad token → HTTP 403. Unknown path → HTTP 404. Malformed JSON → HTTP 400.

## Known limits (v0)

- **Views and `WITHOUT ROWID` tables** can't be browsed or edited: edits target
  rows by rowid. They fail with a clear error before any server starts.
- **Lines typed ahead.** Lines already waiting on stdin when `browse` starts
  (e.g. `cat script.txt | foxy repl`) count as Enter. Interactive terminals and
  `foxy run` aren't affected.
- **Whole numbers above 2^53** lose precision in the page, because browsers
  read JSON numbers as doubles. Storing them from code is unaffected.
- **A blank "Add row"** on a table with `NOT NULL` columns is refused by SQLite
  (the page shows the error and keeps the row so you can fill it in).
- No terminal (TUI) fallback yet; the URL is always printed, so `browse` works
  anywhere a browser can reach 127.0.0.1.
