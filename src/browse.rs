//! `browse name`: a data grid in the browser (Milestone 3).
//!
//! The statement starts a small HTTP server on 127.0.0.1, prints its URL,
//! opens the browser, and serves the page (`browse_page.html`) plus a JSON
//! API until the user clicks Done in the page or presses Enter in the
//! terminal. docs/browse.md is the contract between this file and the page.
//!
//! The server runs on the interpreter's own thread, because a SQLite
//! connection can't be shared between threads: each turn of the loop waits
//! briefly for a request, then checks the terminal for Enter.

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use rusqlite::Connection;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value as Json, json};
use tiny_http::{Header, Method, Request, Response};

use crate::input::{self, TryLine};
use crate::interpreter::{
    column_index, delete_sql, fetch_row, fetch_table, insert_record, seen_types, table_columns,
    to_sql, update_sql, write_rows,
};
use crate::value::Value;

/// The grid page, built into the binary so `foxy` stays a single file.
const PAGE: &str = include_str!("browse_page.html");

const READ_ONLY: &str = "this grid is read-only (a query result, not a table)";

/// How long each turn of the loop waits for a request before checking for
/// Enter: short enough that Enter feels instant, long enough not to spin.
const POLL: Duration = Duration::from_millis(50);

/// What a `browse` shows.
pub enum Grid<'a> {
    /// A table in the open database. Edits are written straight to it.
    Table { db: &'a Connection, name: String },
    /// A list of records, such as a query result. Read-only: edits would
    /// have nowhere to go.
    List {
        name: String,
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
}

/// Runs one `browse` to the end: prints the URL, opens the browser, and
/// serves the grid until the user clicks Done or presses Enter.
pub fn browse(grid: &Grid) -> Result<(), String> {
    // Read the grid once up front, so an unknown table or unreadable column
    // fails as an ordinary error instead of as a page that can't load.
    grid.data()?;
    let server = Server::bind()?;
    let url = server.url();
    println!("browse: {url}  (click Done in the page or press Enter here to continue)");
    open_browser(&url);
    server.serve(grid, enter_pressed)
}

/// True if the user has pressed Enter in the terminal. Once stdin is closed
/// (say, a script run with no terminal), this stays false and only Done in
/// the page can end the browse.
fn enter_pressed() -> bool {
    matches!(input::try_line(), TryLine::Line(_))
}

/// Opens `url` with the OS's default opener, unless `FOXY_NO_BROWSER` is set
/// (for tests, CI, and machines with no browser). Failing to open is not an
/// error: the URL is printed, so the user can open it by hand.
fn open_browser(url: &str) {
    if std::env::var_os("FOXY_NO_BROWSER").is_some() {
        return;
    }
    let mut command = opener(url);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(mut child) = command.spawn() {
        // Reap the opener when it exits, without making `browse` wait for it.
        thread::spawn(move || child.wait());
    }
}

#[cfg(target_os = "macos")]
fn opener(url: &str) -> Command {
    let mut command = Command::new("open");
    command.arg(url);
    command
}

#[cfg(windows)]
fn opener(url: &str) -> Command {
    let mut command = Command::new("cmd");
    // `start` takes its first quoted argument as a window title, hence "".
    command.args(["/C", "start", "", url]);
    command
}

#[cfg(not(any(target_os = "macos", windows)))]
fn opener(url: &str) -> Command {
    let mut command = Command::new("xdg-open");
    command.arg(url);
    command
}

/// A random, unguessable token for one browse, as 32 hex digits. The keys
/// of std's `RandomState` come from the OS's random source (seeded once per
/// thread, then changed for every new instance), so two keyed hashes give
/// 128 bits no other process can predict, with no extra crate.
fn new_token() -> String {
    let part = |n: u8| RandomState::new().hash_one(n);
    format!("{:016x}{:016x}", part(0), part(1))
}

/// The HTTP server for one browse, and the token its API requires.
struct Server {
    http: tiny_http::Server,
    port: u16,
    token: String,
}

impl Server {
    /// Listens on a free port of 127.0.0.1 only, so nothing else on the
    /// network can reach the grid.
    fn bind() -> Result<Server, String> {
        let http = tiny_http::Server::http("127.0.0.1:0")
            .map_err(|e| format!("browse: cannot start the local server: {e}"))?;
        let port = http
            .server_addr()
            .to_ip()
            .map(|addr| addr.port())
            .ok_or("browse: the local server has no TCP port")?;
        Ok(Server {
            http,
            port,
            token: new_token(),
        })
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/?t={}", self.port, self.token)
    }

    /// Answers requests until the page calls `/api/close` or `enter_pressed`
    /// says the user pressed Enter. Taking `enter_pressed` as a parameter
    /// keeps the real stdin out of tests.
    fn serve(&self, grid: &Grid, mut enter_pressed: impl FnMut() -> bool) -> Result<(), String> {
        loop {
            let request = self
                .http
                .recv_timeout(POLL)
                .map_err(|e| format!("browse: the local server failed: {e}"))?;
            if let Some(request) = request
                && self.handle(request, grid)
            {
                return Ok(());
            }
            if enter_pressed() {
                return Ok(());
            }
        }
    }

    /// Answers one request; true if it was the page's Done (`/api/close`).
    fn handle(&self, mut request: Request, grid: &Grid) -> bool {
        let url = request.url().to_string();
        let path = url.split('?').next().unwrap_or_default();
        let method = request.method().clone();

        if method == Method::Get && path == "/" {
            let page =
                Response::from_string(PAGE).with_header(content_type("text/html; charset=utf-8"));
            // The page may already be gone; there is no one to tell.
            let _ = request.respond(page);
            return false;
        }

        let result = self.api(&method, path, &mut request, grid);
        let closing = result.is_ok() && path == "/api/close";
        let (status, body) = match result {
            Ok(body) => (200, body),
            Err(e) => (e.status(), json!({ "ok": false, "error": e.message() })),
        };
        let _ = request.respond(
            Response::from_string(body.to_string())
                .with_status_code(status)
                .with_header(content_type("application/json")),
        );
        closing
    }

    /// One call to the JSON API: checks the token, reads the body, and does
    /// what the path asks.
    fn api(
        &self,
        method: &Method,
        path: &str,
        request: &mut Request,
        grid: &Grid,
    ) -> Result<Json, HttpError> {
        if !path.starts_with("/api/") {
            return Err(HttpError::NotFound);
        }
        if !self.has_token(request) {
            return Err(HttpError::Forbidden);
        }
        let mut body = String::new();
        request
            .as_reader()
            .read_to_string(&mut body)
            .map_err(|e| HttpError::BadRequest(format!("cannot read the request body: {e}")))?;

        Ok(match (method, path) {
            (Method::Get, "/api/data") => outcome(grid.data()),
            (Method::Post, "/api/close") => json!({ "ok": true }),
            (Method::Post, "/api/update" | "/api/insert" | "/api/delete") => match grid.table() {
                Some(table) => table.write(path, &body)?,
                // Refused before the body is read, so every write to a list
                // gets the same answer, whatever it sends.
                None => outcome(Err(READ_ONLY.to_string())),
            },
            _ => return Err(HttpError::NotFound),
        })
    }

    /// The `X-Foxy-Token` header must match: other sites open in the same
    /// browser can send requests to 127.0.0.1, but can't know the token.
    fn has_token(&self, request: &Request) -> bool {
        request
            .headers()
            .iter()
            .any(|h| h.field.equiv("X-Foxy-Token") && h.value.as_str() == self.token)
    }
}

/// A request the API refuses outright. An edit that fails (a bad number, a
/// constraint) is not one of these: it's a normal reply with `"ok": false`.
enum HttpError {
    BadRequest(String),
    Forbidden,
    NotFound,
}

impl HttpError {
    fn status(&self) -> u16 {
        match self {
            HttpError::BadRequest(_) => 400,
            HttpError::Forbidden => 403,
            HttpError::NotFound => 404,
        }
    }

    fn message(&self) -> String {
        match self {
            HttpError::BadRequest(why) => why.clone(),
            HttpError::Forbidden => "missing or wrong X-Foxy-Token".to_string(),
            HttpError::NotFound => "no such page".to_string(),
        }
    }
}

#[derive(Deserialize)]
struct UpdateRequest {
    id: i64,
    column: String,
    /// What the user typed; `null` for a cleared cell.
    value: Option<String>,
}

#[derive(Deserialize)]
struct InsertRequest {
    values: BTreeMap<String, Option<String>>,
}

#[derive(Deserialize)]
struct DeleteRequest {
    id: i64,
}

fn parse_body<T: DeserializeOwned>(body: &str) -> Result<T, HttpError> {
    serde_json::from_str(body).map_err(|e| HttpError::BadRequest(format!("bad JSON: {e}")))
}

/// A grid operation's reply: its result, or `{ "ok": false, "error": ... }`.
fn outcome(result: Result<Json, String>) -> Json {
    result.unwrap_or_else(|error| json!({ "ok": false, "error": error }))
}

fn content_type(value: &str) -> Header {
    Header::from_bytes("Content-Type", value).expect("a fixed header is valid")
}

impl Grid<'_> {
    /// The whole grid, as `GET /api/data` returns it.
    fn data(&self) -> Result<Json, String> {
        let (name, editable, columns, rows) = match self {
            Grid::Table { db, name } => {
                let data = fetch_table(db, name, true)?;
                let rows: Vec<Json> = data
                    .rowids
                    .iter()
                    .zip(&data.rows)
                    .map(|(id, values)| row_json(json!(id), values))
                    .collect();
                (name, true, table_columns(db, name)?, rows)
            }
            Grid::List {
                name,
                columns,
                rows,
            } => {
                let typed = columns
                    .iter()
                    .enumerate()
                    .map(|(i, column)| (column.clone(), seen_types(rows, i)))
                    .collect();
                let rows: Vec<Json> = rows
                    .iter()
                    .map(|values| row_json(Json::Null, values))
                    .collect();
                (name, false, typed, rows)
            }
        };
        let columns: Vec<Json> = columns
            .iter()
            .map(|(name, type_name)| json!({ "name": name, "type": type_name }))
            .collect();
        Ok(json!({ "name": name, "editable": editable, "columns": columns, "rows": rows }))
    }

    /// The table behind an editable grid; `None` for a read-only list.
    fn table(&self) -> Option<Table<'_>> {
        match self {
            Grid::Table { db, name } => Some(Table { db, name }),
            Grid::List { .. } => None,
        }
    }
}

/// The table behind an editable grid. Writes exist only here, so a list
/// can't be written to by mistake.
struct Table<'a> {
    db: &'a Connection,
    name: &'a str,
}

impl Table<'_> {
    /// Does the write `path` names, as asked by the JSON `body`.
    fn write(&self, path: &str, body: &str) -> Result<Json, HttpError> {
        let result = match path {
            "/api/update" => {
                let r: UpdateRequest = parse_body(body)?;
                self.update(r.id, &r.column, r.value.as_deref())
                    .map(|stored| json!({ "ok": true, "value": to_json(&stored) }))
            }
            "/api/insert" => {
                let r: InsertRequest = parse_body(body)?;
                self.insert(&r.values)
                    .map(|row| json!({ "ok": true, "row": row }))
            }
            "/api/delete" => {
                let r: DeleteRequest = parse_body(body)?;
                self.delete(r.id).map(|()| json!({ "ok": true }))
            }
            _ => return Err(HttpError::NotFound),
        };
        Ok(outcome(result))
    }

    /// Column names and declared types, in column order.
    fn columns(&self) -> Result<(Vec<String>, Vec<String>), String> {
        Ok(table_columns(self.db, self.name)?.into_iter().unzip())
    }

    /// Stores what the user typed in one cell, in its own transaction, and
    /// returns the value SQLite kept (a NUMERIC column turns `3.0` into `3`).
    fn update(&self, id: i64, column: &str, typed: Option<&str>) -> Result<Value, String> {
        let (names, types) = self.columns()?;
        let i = column_index(self.name, &names, column)?;
        let value = parse_cell(&names[i], &types[i], typed)?;
        let sql = update_sql(self.name, std::slice::from_ref(&names[i]));
        let changes = vec![(id, vec![to_sql(&names[i], &value)?])];
        if write_rows(self.db, &sql, changes, "update")? == 0 {
            return Err(missing_row(id));
        }
        let row = self.row(id)?;
        Ok(row.into_iter().nth(i).unwrap_or(Value::Null))
    }

    /// Adds a row from what the user typed per column (others get their
    /// default), and returns it as stored, ready for the grid.
    fn insert(&self, typed: &BTreeMap<String, Option<String>>) -> Result<Json, String> {
        let (names, types) = self.columns()?;
        let mut fields = Vec::with_capacity(typed.len());
        for (column, text) in typed {
            let i = column_index(self.name, &names, column)?;
            let value = parse_cell(&names[i], &types[i], text.as_deref())?;
            fields.push((names[i].clone(), value));
        }
        let id = insert_record(self.db, self.name, &names, &fields)?;
        Ok(row_json(json!(id), &self.row(id)?))
    }

    /// Deletes one row by rowid.
    fn delete(&self, id: i64) -> Result<(), String> {
        let sql = delete_sql(self.name);
        match write_rows(self.db, &sql, vec![(id, Vec::new())], "delete")? {
            0 => Err(missing_row(id)),
            _ => Ok(()),
        }
    }

    /// The row with this rowid, as stored now.
    fn row(&self, id: i64) -> Result<Vec<Value>, String> {
        fetch_row(self.db, self.name, id)?.ok_or_else(|| missing_row(id))
    }
}

fn missing_row(id: i64) -> String {
    format!("there is no row with id {id} (it may have been deleted)")
}

/// What the user typed in a cell, as the value to store. The page always
/// sends text; the column's declared type decides what it must parse as,
/// by rules modeled on SQLite's type affinity (see docs/browse.md).
fn parse_cell(column: &str, declared: &str, typed: Option<&str>) -> Result<Value, String> {
    let text = match typed {
        None | Some("") => return Ok(Value::Null),
        Some(text) => text,
    };
    let whole = || text.trim().parse::<i64>().ok().map(Value::Int);
    let number = || {
        text.trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map(Value::Float)
    };
    let declared = declared.to_ascii_uppercase();
    let has = |part: &str| declared.contains(part);

    let (parsed, needs) = if has("INT") {
        (whole(), "a whole number")
    } else if has("REAL") || has("FLOA") || has("DOUB") {
        (number(), "a number")
    } else if has("NUM") || has("DEC") {
        (whole().or_else(number), "a number")
    } else {
        return Ok(Value::Str(text.to_string()));
    };
    parsed.ok_or_else(|| format!("'{column}' needs {needs}"))
}

/// One grid row as JSON: its id (rowid, or null in a list) and its values.
fn row_json(id: Json, values: &[Value]) -> Json {
    json!({ "id": id, "values": values.iter().map(to_json).collect::<Vec<_>>() })
}

/// A Foxy value as JSON for the page. A list or record inside a query result
/// has no cell form, so it's sent as the text Foxy would print.
fn to_json(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Int(n) => json!(n),
        Value::Float(f) => json!(f),
        Value::Str(s) => json!(s),
        Value::Bool(b) => json!(b),
        other => json!(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    /// A fresh SQLite file in the temp dir with a `customers` table covering
    /// each kind of declared type.
    fn temp_db(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("foxy_browse_{name}.db"));
        let _ = std::fs::remove_file(&path);
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE customers (name TEXT NOT NULL, age INTEGER, balance REAL, score NUMERIC, note);
                 INSERT INTO customers VALUES ('Ann', 34, 12.5, 7, NULL);
                 INSERT INTO customers VALUES ('Bo', 17, 0.0, NULL, 'minor');",
            )
            .unwrap();
        path
    }

    /// A browse server running on its own thread, as the interpreter's
    /// thread would run it, never reading stdin.
    struct Running {
        port: u16,
        token: String,
        thread: JoinHandle<Result<(), String>>,
    }

    /// Serves the table in `db`, or a fixed list of records if `db` is None.
    fn start(db: Option<PathBuf>) -> Running {
        let (tx, rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            let conn = db.map(|path| Connection::open(path).unwrap());
            let grid = match &conn {
                Some(db) => Grid::Table {
                    db,
                    name: "customers".to_string(),
                },
                None => Grid::List {
                    name: "people".to_string(),
                    columns: vec!["name".to_string(), "age".to_string()],
                    rows: vec![
                        vec![Value::Str("Ann".into()), Value::Int(34)],
                        vec![Value::Str("Bo".into()), Value::Float(1.5)],
                    ],
                },
            };
            let server = Server::bind()?;
            tx.send((server.port, server.token.clone())).unwrap();
            server.serve(&grid, || false)
        });
        let (port, token) = rx.recv().expect("server should start");
        Running {
            port,
            token,
            thread,
        }
    }

    impl Running {
        /// Sends one request and returns the status code and body, using a
        /// bare-bones HTTP/1.0 client so tests need no extra crate.
        fn send(&self, method: &str, path: &str, token: Option<&str>, body: &str) -> (u16, String) {
            let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
            let token_header = token
                .map(|t| format!("X-Foxy-Token: {t}\r\n"))
                .unwrap_or_default();
            write!(
                stream,
                "{method} {path} HTTP/1.0\r\nHost: localhost\r\n{token_header}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            let status = response[9..12].parse().unwrap();
            let body = response.split_once("\r\n\r\n").unwrap().1.to_string();
            (status, body)
        }

        /// An authorized API call whose JSON reply is returned.
        fn call(&self, method: &str, path: &str, body: &str) -> Json {
            let (status, reply) = self.send(method, path, Some(&self.token), body);
            assert_eq!(status, 200, "{reply}");
            serde_json::from_str(&reply).unwrap()
        }

        /// Clicks Done, and checks that the server loop then returns.
        fn close(self) {
            assert_eq!(self.call("POST", "/api/close", ""), json!({ "ok": true }));
            assert_eq!(self.thread.join().unwrap(), Ok(()));
        }
    }

    #[test]
    fn data_for_a_table_has_rowids_and_declared_types() {
        let path = temp_db("data");
        let server = start(Some(path.clone()));
        let data = server.call("GET", "/api/data", "");
        assert_eq!(
            data,
            json!({
                "name": "customers",
                "editable": true,
                "columns": [
                    { "name": "name", "type": "TEXT" },
                    { "name": "age", "type": "INTEGER" },
                    { "name": "balance", "type": "REAL" },
                    { "name": "score", "type": "NUMERIC" },
                    { "name": "note", "type": "any" },
                ],
                "rows": [
                    { "id": 1, "values": ["Ann", 34, 12.5, 7, null] },
                    { "id": 2, "values": ["Bo", 17, 0.0, null, "minor"] },
                ],
            })
        );
        server.close();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn data_for_a_list_is_read_only_with_seen_types() {
        let server = start(None);
        let data = server.call("GET", "/api/data", "");
        assert_eq!(
            data,
            json!({
                "name": "people",
                "editable": false,
                "columns": [
                    { "name": "name", "type": "string" },
                    { "name": "age", "type": "int|float" },
                ],
                "rows": [
                    { "id": null, "values": ["Ann", 34] },
                    { "id": null, "values": ["Bo", 1.5] },
                ],
            })
        );
        server.close();
    }

    #[test]
    fn update_converts_text_by_declared_type() {
        let path = temp_db("update");
        let server = start(Some(path.clone()));
        let update = |column: &str, value: Json| {
            let body = json!({ "id": 2, "column": column, "value": value });
            server.call("POST", "/api/update", &body.to_string())
        };
        assert_eq!(
            update("age", json!("18")),
            json!({ "ok": true, "value": 18 })
        );
        assert_eq!(
            update("age", json!("eighteen")),
            json!({ "ok": false, "error": "'age' needs a whole number" })
        );
        assert_eq!(
            update("balance", json!("3")),
            json!({ "ok": true, "value": 3.0 })
        );
        assert_eq!(
            update("balance", json!("lots")),
            json!({ "ok": false, "error": "'balance' needs a number" })
        );
        // NUMERIC stores what SQLite kept: 4.0 comes back as a whole number.
        assert_eq!(
            update("score", json!("4.0")),
            json!({ "ok": true, "value": 4 })
        );
        assert_eq!(
            update("score", json!("4.5")),
            json!({ "ok": true, "value": 4.5 })
        );
        assert_eq!(
            update("note", json!("42")),
            json!({ "ok": true, "value": "42" })
        );
        assert_eq!(
            update("note", json!("")),
            json!({ "ok": true, "value": null })
        );
        assert_eq!(
            update("age", json!(null)),
            json!({ "ok": true, "value": null })
        );
        // Column names match case-insensitively, as everywhere in Foxy.
        assert_eq!(
            update("AGE", json!("19")),
            json!({ "ok": true, "value": 19 })
        );
        server.close();

        let conn = Connection::open(&path).unwrap();
        let (age, note): (i64, Option<String>) = conn
            .query_row("SELECT age, note FROM customers WHERE rowid = 2", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((age, note), (19, None));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn failed_updates_explain_why() {
        let path = temp_db("update_errors");
        let server = start(Some(path.clone()));
        let update = |body: Json| server.call("POST", "/api/update", &body.to_string());

        let reply = update(json!({ "id": 1, "column": "name", "value": null }));
        assert_eq!(reply["ok"], json!(false));
        assert!(
            reply["error"].as_str().unwrap().contains("NOT NULL"),
            "{reply}"
        );

        let reply = update(json!({ "id": 1, "column": "nmae", "value": "x" }));
        assert!(
            reply["error"]
                .as_str()
                .unwrap()
                .starts_with("unknown column 'nmae'")
        );

        let reply = update(json!({ "id": 99, "column": "name", "value": "x" }));
        assert_eq!(
            reply["error"],
            json!("there is no row with id 99 (it may have been deleted)")
        );
        server.close();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn insert_returns_the_stored_row() {
        let path = temp_db("insert");
        let server = start(Some(path.clone()));
        let reply = server.call(
            "POST",
            "/api/insert",
            r#"{ "values": { "name": "Fay", "age": "40", "score": "2.0" } }"#,
        );
        assert_eq!(
            reply,
            json!({ "ok": true, "row": { "id": 3, "values": ["Fay", 40, null, 2, null] } })
        );
        let reply = server.call("POST", "/api/insert", r#"{ "values": { "age": "x" } }"#);
        assert_eq!(
            reply,
            json!({ "ok": false, "error": "'age' needs a whole number" })
        );
        server.close();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn delete_removes_one_row_by_id() {
        let path = temp_db("delete");
        let server = start(Some(path.clone()));
        assert_eq!(
            server.call("POST", "/api/delete", r#"{ "id": 1 }"#),
            json!({ "ok": true })
        );
        let reply = server.call("POST", "/api/delete", r#"{ "id": 1 }"#);
        assert_eq!(reply["ok"], json!(false));
        let rows = server.call("GET", "/api/data", "")["rows"].clone();
        assert_eq!(
            rows,
            json!([{ "id": 2, "values": ["Bo", 17, 0.0, null, "minor"] }])
        );
        server.close();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_list_rejects_every_write() {
        let server = start(None);
        let read_only = json!({ "ok": false, "error": READ_ONLY });
        // Rows of a list have no id, so the page may well send null.
        let update = r#"{ "id": null, "column": "age", "value": "1" }"#;
        assert_eq!(server.call("POST", "/api/update", update), read_only);
        let insert = r#"{ "values": { "age": "1" } }"#;
        assert_eq!(server.call("POST", "/api/insert", insert), read_only);
        assert_eq!(
            server.call("POST", "/api/delete", r#"{ "id": 1 }"#),
            read_only
        );
        server.close();
    }

    #[test]
    fn refuses_bad_tokens_unknown_paths_and_bad_json() {
        let path = temp_db("refusals");
        let server = start(Some(path.clone()));
        assert_eq!(server.send("GET", "/api/data", None, "").0, 403);
        assert_eq!(server.send("GET", "/api/data", Some("guess"), "").0, 403);
        // Without the token, even Done is refused.
        assert_eq!(server.send("POST", "/api/close", None, "").0, 403);

        let token = Some(server.token.as_str());
        assert_eq!(server.send("GET", "/api/nope", token, "").0, 404);
        assert_eq!(server.send("GET", "/api/close", token, "").0, 404);
        assert_eq!(server.send("GET", "/favicon.ico", None, "").0, 404);
        assert_eq!(server.send("POST", "/api/delete", token, "{ id: 1").0, 400);
        assert_eq!(
            server.send("POST", "/api/delete", token, r#"{"id":"1"}"#).0,
            400
        );

        let (status, page) = server.send("GET", "/?t=anything", None, "");
        assert_eq!((status, page.as_str()), (200, PAGE));
        server.close();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn enter_ends_the_loop() {
        let server = Server::bind().unwrap();
        let grid = Grid::List {
            name: "empty".to_string(),
            columns: Vec::new(),
            rows: Vec::new(),
        };
        assert_eq!(server.serve(&grid, || true), Ok(()));
    }

    #[test]
    fn tokens_are_long_and_differ() {
        let (a, b) = (new_token(), new_token());
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn parse_cell_follows_the_declared_type() {
        let parse = |declared: &str, typed: &str| parse_cell("c", declared, Some(typed));
        assert_eq!(parse("BIGINT", " 42 "), Ok(Value::Int(42)));
        assert_eq!(
            parse("INTEGER", "4.0"),
            Err("'c' needs a whole number".into())
        );
        assert_eq!(parse("DOUBLE PRECISION", "1e3"), Ok(Value::Float(1000.0)));
        assert_eq!(parse("FLOAT", "inf"), Err("'c' needs a number".into()));
        assert_eq!(parse("DECIMAL(10,2)", "7"), Ok(Value::Int(7)));
        assert_eq!(parse("numeric", "7.25"), Ok(Value::Float(7.25)));
        assert_eq!(parse("VARCHAR(20)", " 7 "), Ok(Value::Str(" 7 ".into())));
        assert_eq!(parse("any", "x"), Ok(Value::Str("x".into())));
        assert_eq!(parse("INTEGER", ""), Ok(Value::Null));
        assert_eq!(parse_cell("c", "REAL", None), Ok(Value::Null));
    }
}
