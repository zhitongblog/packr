//! `ziplark-mcp` — a Model Context Protocol server exposing the Ziplark engine to
//! any LLM. Read operations (list / info / test) are always available; the
//! mutating tools (extract / create) require the `--allow-write` flag.
//!
//! Transport: newline-delimited JSON-RPC 2.0 over stdin/stdout (the MCP stdio
//! transport). Logs go to stderr so they never corrupt the protocol stream.

use ziplark_core::{
    add, convert, create, detect, detect_by_extension, diff, extract, grep, hash, list,
    parse_byte_size, read_entry, remove, rename, test, ConvertOptions, CreateOptions, DiffOptions,
    ExtractOptions, Format, GrepOptions, HashAlgorithm, HashOptions, Level, ListOptions, MatchMode,
    ReadOptions, RemoveOptions, RenameOptions, Selector, DEFAULT_GREP_MAX_FILE_SIZE,
    DEFAULT_GREP_MAX_MATCHES,
};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;

const PROTOCOL_VERSION: &str = "2024-11-05";

fn main() {
    let allow_write = std::env::args().any(|a| a == "--allow-write");
    eprintln!(
        "ziplark-mcp {} started (write tools: {})",
        env!("CARGO_PKG_VERSION"),
        if allow_write { "enabled" } else { "disabled (read-only)" }
    );

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("ziplark-mcp: bad JSON: {e}");
                continue;
            }
        };
        if let Some(resp) = handle(&req, allow_write) {
            let mut out = stdout.lock();
            let _ = writeln!(out, "{resp}");
            let _ = out.flush();
        }
    }
}

fn handle(req: &Value, allow_write: bool) -> Option<Value> {
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = req.get("id").cloned();

    match method {
        "initialize" => Some(reply(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "ziplark", "version": env!("CARGO_PKG_VERSION") }
            }),
        )),
        // Notifications carry no id and expect no response.
        "notifications/initialized" | "notifications/cancelled" => None,
        "ping" => Some(reply(id, json!({}))),
        "tools/list" => Some(reply(id, json!({ "tools": tool_defs(allow_write) }))),
        "tools/call" => Some(handle_call(id, req, allow_write)),
        other => Some(error(id, -32601, &format!("method not found: {other}"))),
    }
}

fn reply(id: Option<Value>, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: Option<Value>, code: i64, msg: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } })
}

/// A tool result: text content, optionally flagged as an error.
fn tool_result(id: Option<Value>, text: String, is_error: bool) -> Value {
    reply(
        id,
        json!({ "content": [ { "type": "text", "text": text } ], "isError": is_error }),
    )
}

fn tool_defs(allow_write: bool) -> Vec<Value> {
    let pw = json!({ "type": "string", "description": "Password for encrypted archives" });
    let mut tools = vec![
        json!({
            "name": "ziplark_info",
            "description": "What kind of archive this is and what shape it is in, without listing \
its entries: format, entry count, sizes, whether it is encrypted, and — for a RAR set — which \
volumes are present, whether one is missing, whether it is solid, and its comment.",
            "inputSchema": { "type": "object", "required": ["path"],
                "properties": { "path": { "type": "string" }, "password": pw.clone() } }
        }),
        json!({
            "name": "ziplark_list",
            "description": "List the entries inside an archive (zip, 7z, rar, tar.*, gz/bz2/xz/zst, iso). \
Paged: returns at most `limit` entries (default 200) starting at `offset`, plus the total count, \
so a huge archive never floods the context. Narrow with `include` before paging when you are \
looking for something specific. A multi-volume RAR set (`x.part01.rar`, or the older `x.rar` + \
`x.r00`) is one archive: pass any one of its files and the whole set is listed, with the volumes \
reported and any missing one named.",
            "inputSchema": { "type": "object", "required": ["path"],
                "properties": {
                    "path": { "type": "string" },
                    "password": pw.clone(),
                    "offset": { "type": "integer", "minimum": 0,
                        "description": "Index of the first entry to return (default 0). Use the \
`next_offset` from the previous response to page forward." },
                    "limit": { "type": "integer", "minimum": 1,
                        "description": "Maximum entries to return (default 200, capped at 2000)." },
                    "include": { "type": "array", "items": { "type": "string" },
                        "description": "Only entries matching one of these path patterns. A pattern \
with `*` or `?` is matched as a glob against the whole path; otherwise it is a substring match. \
Filtering happens before paging." },
                    "dirs": { "type": "boolean",
                        "description": "false = files only, true = directories only. Omit for both." }
                } }
        }),
        json!({
            "name": "ziplark_test",
            "description": "Verify archive integrity by decompressing every entry and checking its \
checksum. Writes nothing. Reports every entry that fails, not just the first, so a damaged archive \
can be triaged — and says so if a volume of a multi-volume set is missing.",
            "inputSchema": { "type": "object", "required": ["path"],
                "properties": { "path": { "type": "string" }, "password": pw.clone() } }
        }),
        json!({
            "name": "ziplark_read",
            "description": "Read a single entry inside an archive into memory without extracting \
anything to disk. Always available in read-only mode. Returns UTF-8 text (or a hex preview for \
binary files) along with the entry's full size and `next_offset` so large files can be paged.",
            "inputSchema": { "type": "object", "required": ["path", "entry"],
                "properties": {
                    "path": { "type": "string" },
                    "entry": { "type": "string", "description": "Entry path inside the archive" },
                    "password": pw.clone(),
                    "offset": { "type": "integer", "minimum": 0,
                        "description": "Byte offset inside the entry to start reading from (default 0)" },
                    "max_bytes": { "type": "integer", "minimum": 1,
                        "description": "Maximum bytes to return (default 262144, capped at 4194304)" }
                } }
        }),
        json!({
            "name": "ziplark_grep",
            "description": "Search for a text pattern across files inside an archive without \
extracting anything to disk. Always available in read-only mode. Returns matching file paths, \
1-based line numbers, and line text.",
            "inputSchema": { "type": "object", "required": ["path", "pattern"],
                "properties": {
                    "path": { "type": "string" },
                    "pattern": { "type": "string", "description": "Substring pattern to search for inside archive files" },
                    "password": pw.clone(),
                    "case_insensitive": { "type": "boolean", "description": "Case-insensitive search (default false)" },
                    "include": { "type": "array", "items": { "type": "string" },
                        "description": "Only search entries matching one of these path patterns (e.g. [\"*.rs\", \"src/*\"])" },
                    "exact": { "type": "boolean", "description": "Treat `include` as exact entry paths" },
                    "max_matches": { "type": "integer", "minimum": 1,
                        "description": "Maximum matching lines to return (default 200, capped at 2000)" }
                } }
        }),
        json!({
            "name": "ziplark_diff",
            "description": "Compare two archives of any readable format in memory without extracting \
anything to disk. Reports added, removed, modified, and unchanged entries, and optionally produces \
unified text diff patches (`content: true`) for modified UTF-8 files.",
            "inputSchema": { "type": "object", "required": ["left", "right"],
                "properties": {
                    "left": { "type": "string", "description": "Left (old) archive path" },
                    "right": { "type": "string", "description": "Right (new) archive path" },
                    "left_password": { "type": "string", "description": "Password for left archive" },
                    "right_password": { "type": "string", "description": "Password for right archive" },
                    "content": { "type": "boolean", "description": "Include unified text diff patches for modified text files (default false)" },
                    "include": { "type": "array", "items": { "type": "string" },
                        "description": "Only compare entries matching one of these path patterns" },
                    "exact": { "type": "boolean", "description": "Treat `include` as exact entry paths" }
                } }
        }),
        json!({
            "name": "ziplark_hash",
            "description": "Compute cryptographic or CRC checksums (sha256, sha1, crc32) for entries \
inside an archive without writing anything to disk. Always available in read-only mode.",
            "inputSchema": { "type": "object", "required": ["path"],
                "properties": {
                    "path": { "type": "string" },
                    "algorithm": { "type": "string", "description": "sha256 (default), sha1, or crc32" },
                    "password": pw.clone(),
                    "include": { "type": "array", "items": { "type": "string" },
                        "description": "Only hash entries matching one of these path patterns" },
                    "exact": { "type": "boolean", "description": "Treat `include` as exact entry paths" }
                } }
        }),
    ];
    if allow_write {
        tools.push(json!({
            "name": "ziplark_extract",
            "description": "Extract an archive into a destination directory. No entry can be \
written outside `dest`, whatever the archive claims. For a multi-volume RAR/7z/ZIP set, pass any \
one of its files.",
            "inputSchema": { "type": "object", "required": ["path", "dest"],
                "properties": {
                    "path": { "type": "string" },
                    "dest": { "type": "string", "description": "Destination directory" },
                    "password": pw.clone(),
                    "overwrite": { "type": "boolean" },
                    "smart": { "type": "boolean",
                        "description": "Anti-tarbomb smart folder: wrap multiple top-level items \
into `dest/<archive-stem>/`, or extract directly into `dest` when the archive already has a single \
top-level folder." },
                    "include": { "type": "array", "items": { "type": "string" },
                        "description": "Only extract entries matching one of these patterns. A \
pattern with `*` or `?` is matched as a glob against the whole path; otherwise it is a substring \
match — unless `exact` is set." },
                    "exact": { "type": "boolean",
                        "description": "Treat `include` as complete entry paths, exactly as \
ziplark_list reports them, instead of patterns. Use this to pull out specific files you have \
already seen in a listing: `docs/a.txt` then means that entry and nothing else. A pattern naming \
a directory takes everything under it." },
                    "keep_broken": { "type": "boolean",
                        "description": "Carry on past entries that cannot be extracted and list \
them in `failed`, instead of failing the whole operation at the first one. This is how you get the \
readable files out of a damaged archive, or out of a volume set with a volume missing." }
                } }
        }));
        tools.push(json!({
            "name": "ziplark_create",
            "description": "Create an archive from files/directories. Format inferred from the output extension unless 'format' is given. Pass `split_size` (e.g. '100M', '2G') to slice the output into `.001`, `.002`, … volumes.",
            "inputSchema": { "type": "object", "required": ["output", "inputs"],
                "properties": {
                    "output": { "type": "string" },
                    "inputs": { "type": "array", "items": { "type": "string" } },
                    "format": { "type": "string", "description": "zip|7z|tar|tar.gz|tar.bz2|tar.xz|tar.zst|tar.lz4|gz|bz2|xz|zst|lz4" },
                    "level": { "type": "string", "description": "store|fast|default|best" },
                    "password": pw.clone(),
                    "split_size": { "type": "string", "description": "Optional volume split size, e.g. '100M', '700M', '2G'" }
                } }
        }));
        tools.push(json!({
            "name": "ziplark_add",
            "description": "Add or replace files/directories inside an existing archive (zip, 7z, tar.*), or create it if it does not exist.",
            "inputSchema": { "type": "object", "required": ["archive", "inputs"],
                "properties": {
                    "archive": { "type": "string" },
                    "inputs": { "type": "array", "items": { "type": "string" } },
                    "level": { "type": "string", "description": "store|fast|default|best" },
                    "password": pw.clone()
                } }
        }));
        tools.push(json!({
            "name": "ziplark_remove",
            "description": "Remove entries matching `include` from an existing archive (zip, 7z, tar.*).",
            "inputSchema": { "type": "object", "required": ["archive", "include"],
                "properties": {
                    "archive": { "type": "string" },
                    "include": { "type": "array", "items": { "type": "string" },
                        "description": "Entry paths or patterns to remove from the archive" },
                    "exact": { "type": "boolean",
                        "description": "Treat `include` as exact entry paths (a directory removes everything under it)" },
                    "level": { "type": "string", "description": "store|fast|default|best" },
                    "password": pw.clone()
                } }
        }));
        tools.push(json!({
            "name": "ziplark_rename",
            "description": "Atomically rename or move an entry (or directory prefix) inside an existing archive (zip, 7z, tar.*). For ZIP archives this performs a zero-recompression raw stream copy.",
            "inputSchema": { "type": "object", "required": ["archive", "from", "to"],
                "properties": {
                    "archive": { "type": "string" },
                    "from": { "type": "string", "description": "Existing entry path or directory prefix inside the archive" },
                    "to": { "type": "string", "description": "New entry path or directory prefix inside the archive" },
                    "level": { "type": "string", "description": "store|fast|default|best" },
                    "password": pw.clone()
                } }
        }));
        tools.push(json!({
            "name": "ziplark_convert",
            "description": "Convert an archive from any readable format (including RAR, 7z, CAB, DEB, RPM, PKG, XAR, ISO, ZIP, tar.*) into another archive format (zip, 7z, tar.*).",
            "inputSchema": { "type": "object", "required": ["source", "output"],
                "properties": {
                    "source": { "type": "string", "description": "Source archive path" },
                    "output": { "type": "string", "description": "Destination archive path" },
                    "format": { "type": "string", "description": "Target format (inferred from output extension if omitted)" },
                    "level": { "type": "string", "description": "store|fast|default|best" },
                    "password": pw
                } }
        }));
    }
    tools
}

fn handle_call(id: Option<Value>, req: &Value, allow_write: bool) -> Value {
    let params = req.get("params").cloned().unwrap_or(json!({}));
    let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(json!({}));

    let result: Result<String, String> = match name {
        "ziplark_info" => call_info(&args),
        "ziplark_list" => call_list(&args),
        "ziplark_test" => call_test(&args),
        "ziplark_read" => call_read(&args),
        "ziplark_grep" => call_grep(&args),
        "ziplark_diff" => call_diff(&args),
        "ziplark_hash" => call_hash(&args),
        "ziplark_extract" if allow_write => call_extract(&args),
        "ziplark_create" if allow_write => call_create(&args),
        "ziplark_add" if allow_write => call_add(&args),
        "ziplark_remove" if allow_write => call_remove(&args),
        "ziplark_rename" if allow_write => call_rename(&args),
        "ziplark_convert" if allow_write => call_convert(&args),
        "ziplark_extract"
        | "ziplark_create"
        | "ziplark_add"
        | "ziplark_remove"
        | "ziplark_rename"
        | "ziplark_convert" => {
            Err("write tools are disabled; start ziplark-mcp with --allow-write".into())
        }
        other => return error(id, -32602, &format!("unknown tool: {other}")),
    };

    match result {
        Ok(text) => tool_result(id, text, false),
        Err(e) => tool_result(id, format!("error: {e}"), true),
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("missing required string argument '{key}'"))
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(|v| v.as_str()).map(String::from)
}

fn jsonify<T: serde::Serialize>(v: &T) -> Result<String, String> {
    serde_json::to_string_pretty(v).map_err(|e| e.to_string())
}

fn call_info(args: &Value) -> Result<String, String> {
    let path = str_arg(args, "path")?;
    match detect(std::path::Path::new(path)) {
        Some(f) => {
            let mut out = json!({ "path": path, "format": f.extension(),
                "label": f.label(), "can_create": f.can_create() });
            // Reading the headers is what makes this worth calling: volumes,
            // solidity, a comment, whether the set is complete. An archive we
            // cannot open still reports its format, with the reason attached.
            match list(
                path,
                &ListOptions {
                    password: opt_str(args, "password"),
                    encoding: opt_str(args, "encoding"),
                },
            ) {
                Ok(info) => {
                    out["entries"] = json!(info.entries.len());
                    out["total_size"] = json!(info.total_size);
                    out["total_compressed"] = json!(info.total_compressed);
                    out["encrypted"] = json!(info.encrypted);
                    out["attributes"] = serde_json::to_value(info.attributes)
                        .unwrap_or(Value::Null);
                    if !info.volumes.is_empty() {
                        out["volumes"] = json!(info.volumes);
                    }
                    if let Some(missing) = info.missing_volume {
                        out["missing_volume"] = json!(missing);
                        out["hint"] = json!("This multi-volume set is incomplete. Find the \
missing volume, or extract with keep_broken=true to get what the volumes on hand contain.");
                    }
                    if let Some(comment) = info.comment {
                        out["comment"] = json!(comment);
                    }
                }
                Err(e) => out["error"] = json!(e.to_string()),
            }
            jsonify(&out)
        }
        None => Err(format!("unrecognized archive format: {path}")),
    }
}

/// Default page size for `ziplark_list`. An archive can hold hundreds of
/// thousands of entries; returning them all is what turns one tool call into a
/// million tokens, so the caller has to ask for more explicitly.
const LIST_DEFAULT_LIMIT: usize = 200;
const LIST_MAX_LIMIT: usize = 2000;

fn call_list(args: &Value) -> Result<String, String> {
    let path = str_arg(args, "path")?;
    let info = list(
        path,
        &ListOptions {
            password: opt_str(args, "password"),
            encoding: opt_str(args, "encoding"),
        },
    )
        .map_err(|e| e.to_string())?;

    let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).clamp(1, LIST_MAX_LIMIT))
        .unwrap_or(LIST_DEFAULT_LIMIT);
    let include: Vec<String> = args
        .get("include")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    // The engine's matcher, so `include` here means exactly what it means to
    // ziplark_extract and to the CLI.
    let selector = Selector::new(&include, MatchMode::Auto);
    let dirs_only = args.get("dirs").and_then(|v| v.as_bool());

    let total_entries = info.entries.len();
    let matched: Vec<&ziplark_core::ArchiveEntry> = info
        .entries
        .iter()
        .filter(|e| match dirs_only {
            Some(true) => e.is_dir,
            Some(false) => !e.is_dir,
            None => true,
        })
        .filter(|e| selector.matches(&e.path))
        .collect();

    let matched_entries = matched.len();
    let page: Vec<&ziplark_core::ArchiveEntry> =
        matched.into_iter().skip(offset).take(limit).collect();
    let returned = page.len();
    let next_offset = offset + returned;
    let truncated = next_offset < matched_entries;

    let mut out = json!({
        "path": info.path,
        "format": info.format,
        "encrypted": info.encrypted,
        "total_size": info.total_size,
        "total_compressed": info.total_compressed,
        "total_entries": total_entries,
        "matched_entries": matched_entries,
        "offset": offset,
        "returned": returned,
        "truncated": truncated,
        "next_offset": if truncated { json!(next_offset) } else { Value::Null },
        "entries": page,
        "attributes": serde_json::to_value(info.attributes).unwrap_or(Value::Null),
    });
    // A RAR set is several files; say which, and say so when one is absent
    // rather than letting the listing look complete.
    if !info.volumes.is_empty() {
        out["volumes"] = json!(info.volumes);
    }
    if let Some(missing) = &info.missing_volume {
        out["missing_volume"] = json!(missing);
        out["warning"] = json!(format!(
            "This listing is incomplete: the archive continues into {}, which is not on disk.",
            missing.display()
        ));
    }
    if let Some(comment) = &info.comment {
        out["comment"] = json!(comment);
    }
    if truncated {
        out["hint"] = json!(format!(
            "Showing {returned} of {matched_entries} matching entries. Call ziplark_list again \
with offset={next_offset} for the next page, or pass `include` to narrow the search instead \
of paging through everything."
        ));
        // An arbitrary 200-of-20000 slice tells you nothing about the shape of
        // the archive. A count per top-level directory does, for a few hundred
        // bytes, and is what makes a huge archive explorable instead of just
        // pageable.
        out["top_level"] = json!(top_level_summary(&info.entries));
    }
    jsonify(&out)
}

/// Entry counts grouped by first path segment, so a caller can see the layout of
/// a large archive without paging through it. Capped so the summary itself can
/// never become the thing that floods the context.
const SUMMARY_MAX_GROUPS: usize = 50;

fn group_at_depth(entries: &[ziplark_core::ArchiveEntry], depth: usize) -> (Vec<String>, std::collections::HashMap<String, u64>) {
    let mut order: Vec<String> = Vec::new();
    let mut counts: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for e in entries {
        let segs: Vec<&str> = e.path.split('/').filter(|s| !s.is_empty()).collect();
        if segs.is_empty() {
            continue;
        }
        let take = depth.min(segs.len());
        let key = segs[..take].join("/");
        let n = counts.entry(key.clone()).or_insert(0);
        if *n == 0 {
            order.push(key);
        }
        *n += 1;
    }
    (order, counts)
}

fn top_level_summary(entries: &[ziplark_core::ArchiveEntry]) -> Vec<Value> {
    // A single top-level directory ("everything is under src/") tells the caller
    // nothing, so descend until the tree actually branches.
    let mut chosen = group_at_depth(entries, 1);
    for depth in 2..=3 {
        if chosen.0.len() > 1 {
            break;
        }
        let deeper = group_at_depth(entries, depth);
        if deeper.0.len() <= chosen.0.len() {
            break; // no more structure to find
        }
        chosen = deeper;
    }
    let (order, counts) = chosen;

    let shown = order.len().min(SUMMARY_MAX_GROUPS);
    let mut out: Vec<Value> = order[..shown]
        .iter()
        .map(|k| json!({ "prefix": k, "entries": counts[k] }))
        .collect();
    if order.len() > shown {
        out.push(json!({ "prefix": "…", "entries": Value::Null,
            "note": format!("{} more groups not shown", order.len() - shown) }));
    }
    out
}

/// A thoroughly corrupt archive can report every entry as bad, which is the
/// same context blowup as an unpaged listing. Report the count in full but only
/// name the first few.
const TEST_MAX_LISTED_BAD: usize = 50;

fn call_test(args: &Value) -> Result<String, String> {
    let path = str_arg(args, "path")?;
    let report = test(
        path,
        &ListOptions {
            password: opt_str(args, "password"),
            encoding: opt_str(args, "encoding"),
        },
        None,
    )
        .map_err(|e| e.to_string())?;

    let bad_total = report.bad_entries.len();
    let listed: Vec<&String> = report.bad_entries.iter().take(TEST_MAX_LISTED_BAD).collect();
    let mut out = json!({
        "ok": report.ok,
        "entries_tested": report.entries_tested,
        "bad_entry_count": bad_total,
        "bad_entries": listed,
    });
    if bad_total > listed.len() {
        out["bad_entries_truncated"] = json!(true);
        out["hint"] = json!(format!(
            "{bad_total} entries failed; naming the first {}. The archive is badly damaged.",
            listed.len()
        ));
    }
    jsonify(&out)
}

fn call_extract(args: &Value) -> Result<String, String> {
    let path = str_arg(args, "path")?;
    let dest = str_arg(args, "dest")?;
    let exact = args.get("exact").and_then(|v| v.as_bool()).unwrap_or(false);
    let opts = ExtractOptions {
        password: opt_str(args, "password"),
        dest: PathBuf::from(dest),
        overwrite: args.get("overwrite").and_then(|v| v.as_bool()).unwrap_or(false),
        include: args
            .get("include")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default(),
        match_mode: if exact { MatchMode::Exact } else { MatchMode::Auto },
        keep_broken: args.get("keep_broken").and_then(|v| v.as_bool()).unwrap_or(false),
        smart: args.get("smart").and_then(|v| v.as_bool()).unwrap_or(false),
        encoding: opt_str(args, "encoding"),
    };
    let report = extract(path, &opts, None).map_err(|e| e.to_string())?;

    let mut out = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    // A partial success has to read as one: the counts on their own look like a
    // clean extraction.
    if !report.failed.is_empty() || !report.partial.is_empty() {
        let listed = report.failed.len().min(TEST_MAX_LISTED_BAD);
        out["failed"] = json!(report.failed[..listed]);
        out["failed_count"] = json!(report.failed.len());
        let mut hint = format!("{} files were written.", report.files_written);
        if !report.failed.is_empty() {
            hint.push_str(&format!(
                " {} thing(s) could not be read — see `failed`.",
                report.failed.len()
            ));
        }
        if !report.partial.is_empty() {
            hint.push_str(&format!(
                " {} file(s) are on disk but incomplete, holding only what the archive actually contained — see `partial`.",
                report.partial.len()
            ));
        }
        out["hint"] = json!(hint);
    }
    jsonify(&out)
}

fn call_create(args: &Value) -> Result<String, String> {
    let output = str_arg(args, "output")?;
    let inputs: Vec<PathBuf> = args
        .get("inputs")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(PathBuf::from)).collect())
        .unwrap_or_default();
    if inputs.is_empty() {
        return Err("'inputs' must be a non-empty array of paths".into());
    }
    let fmt = match opt_str(args, "format") {
        Some(s) => parse_format(&s)?,
        None => detect(std::path::Path::new(output))
            .or_else(|| format_from_name(output))
            .ok_or_else(|| format!("cannot infer format from '{output}'; pass 'format'"))?,
    };
    let split_size = match opt_str(args, "split_size") {
        Some(s) if !s.trim().is_empty() => Some(parse_byte_size(&s).map_err(|e| e.to_string())?),
        _ => None,
    };
    let opts = CreateOptions {
        format: fmt,
        level: parse_level(opt_str(args, "level").as_deref()),
        password: opt_str(args, "password"),
        split_size,
    };
    let report = create(output, &inputs, &opts, None).map_err(|e| e.to_string())?;
    jsonify(&report)
}

const READ_DEFAULT_MAX_BYTES: u64 = 256 * 1024;
const READ_CAP_MAX_BYTES: u64 = 4 * 1024 * 1024;

fn call_read(args: &Value) -> Result<String, String> {
    let path = str_arg(args, "path")?;
    let entry = str_arg(args, "entry")?;
    let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
    let max_bytes = args
        .get("max_bytes")
        .and_then(|v| v.as_u64())
        .map(|n| n.clamp(1, READ_CAP_MAX_BYTES))
        .unwrap_or(READ_DEFAULT_MAX_BYTES);

    let opts = ReadOptions {
        password: opt_str(args, "password"),
        offset,
        max_bytes,
        encoding: opt_str(args, "encoding"),
    };
    let content = read_entry(path, entry, &opts).map_err(|e| e.to_string())?;
    let returned_bytes = content.bytes.len() as u64;
    let next_offset = content.offset + returned_bytes;
    let is_binary = content.bytes.contains(&0) || std::str::from_utf8(&content.bytes).is_err();

    let mut out = json!({
        "path": content.path,
        "size": content.size,
        "offset": content.offset,
        "returned_bytes": returned_bytes,
        "truncated": content.truncated,
        "next_offset": if content.truncated { json!(next_offset) } else { Value::Null },
        "is_binary": is_binary,
    });
    if !is_binary {
        out["text"] = json!(String::from_utf8_lossy(&content.bytes));
    } else {
        // For binary data, include a compact hex preview of the first 256 bytes.
        let preview_len = content.bytes.len().min(256);
        let hex: String = content.bytes[..preview_len]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ");
        out["hex_preview"] = json!(hex);
    }
    if content.truncated {
        out["hint"] = json!(format!(
            "Read {returned_bytes} bytes starting at offset {}. Call ziplark_read with \
offset={next_offset} for the next chunk.",
            content.offset
        ));
    }
    jsonify(&out)
}

fn call_add(args: &Value) -> Result<String, String> {
    let archive = str_arg(args, "archive")?;
    let inputs: Vec<PathBuf> = args
        .get("inputs")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(PathBuf::from)).collect())
        .unwrap_or_default();
    if inputs.is_empty() {
        return Err("'inputs' must be a non-empty array of paths".into());
    }
    let fmt = detect(std::path::Path::new(archive))
        .or_else(|| format_from_name(archive))
        .ok_or_else(|| format!("cannot infer archive format from '{archive}'"))?;
    let opts = CreateOptions {
        format: fmt,
        level: parse_level(opt_str(args, "level").as_deref()),
        password: opt_str(args, "password"),
        split_size: None,
    };
    let report = add(archive, &inputs, &opts, None).map_err(|e| e.to_string())?;
    jsonify(&report)
}

const GREP_DEFAULT_MAX_MATCHES: usize = 200;
const GREP_CAP_MAX_MATCHES: usize = 2000;

fn call_grep(args: &Value) -> Result<String, String> {
    let path = str_arg(args, "path")?;
    let pattern = str_arg(args, "pattern")?;
    let exact = args.get("exact").and_then(|v| v.as_bool()).unwrap_or(false);
    let include: Vec<String> = args
        .get("include")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let max_matches = args
        .get("max_matches")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).clamp(1, GREP_CAP_MAX_MATCHES))
        .unwrap_or(GREP_DEFAULT_MAX_MATCHES);

    let opts = GrepOptions {
        password: opt_str(args, "password"),
        case_insensitive: args
            .get("case_insensitive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        include,
        match_mode: if exact { MatchMode::Exact } else { MatchMode::Auto },
        max_matches: max_matches.max(1).min(DEFAULT_GREP_MAX_MATCHES.max(GREP_CAP_MAX_MATCHES)),
        max_file_size: DEFAULT_GREP_MAX_FILE_SIZE,
    };
    let report = grep(path, pattern, &opts, None).map_err(|e| e.to_string())?;
    jsonify(&report)
}

fn call_remove(args: &Value) -> Result<String, String> {
    let archive = str_arg(args, "archive")?;
    let include: Vec<String> = args
        .get("include")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if include.is_empty() {
        return Err("'include' must be a non-empty array of entry paths or patterns".into());
    }
    let exact = args.get("exact").and_then(|v| v.as_bool()).unwrap_or(false);
    let opts = RemoveOptions {
        password: opt_str(args, "password"),
        include,
        match_mode: if exact { MatchMode::Exact } else { MatchMode::Auto },
        level: parse_level(opt_str(args, "level").as_deref()),
    };
    let report = remove(archive, &opts, None).map_err(|e| e.to_string())?;
    jsonify(&report)
}

fn call_convert(args: &Value) -> Result<String, String> {
    let source = str_arg(args, "source")?;
    let output = str_arg(args, "output")?;
    let fmt = match opt_str(args, "format") {
        Some(s) => parse_format(&s)?,
        None => detect(std::path::Path::new(output))
            .or_else(|| format_from_name(output))
            .ok_or_else(|| format!("cannot infer format from '{output}'; pass 'format'"))?,
    };
    let opts = ConvertOptions {
        read_password: opt_str(args, "password"),
        create: CreateOptions {
            format: fmt,
            level: parse_level(opt_str(args, "level").as_deref()),
            password: None,
            split_size: None,
        },
    };
    let report = convert(source, output, &opts, None).map_err(|e| e.to_string())?;
    jsonify(&report)
}

fn call_rename(args: &Value) -> Result<String, String> {
    let archive = str_arg(args, "archive")?;
    let from = str_arg(args, "from")?;
    let to = str_arg(args, "to")?;
    let opts = RenameOptions {
        password: opt_str(args, "password"),
        level: parse_level(opt_str(args, "level").as_deref()),
    };
    let report = rename(archive, from, to, &opts, None).map_err(|e| e.to_string())?;
    jsonify(&report)
}

fn call_diff(args: &Value) -> Result<String, String> {
    let left = str_arg(args, "left")?;
    let right = str_arg(args, "right")?;
    let exact = args.get("exact").and_then(|v| v.as_bool()).unwrap_or(false);
    let include: Vec<String> = args
        .get("include")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let opts = DiffOptions {
        left_password: opt_str(args, "left_password"),
        right_password: opt_str(args, "right_password"),
        content: args.get("content").and_then(|v| v.as_bool()).unwrap_or(false),
        include,
        match_mode: if exact { MatchMode::Exact } else { MatchMode::Auto },
    };
    let report = diff(left, right, &opts, None).map_err(|e| e.to_string())?;
    jsonify(&report)
}

fn call_hash(args: &Value) -> Result<String, String> {
    let path = str_arg(args, "path")?;
    let exact = args.get("exact").and_then(|v| v.as_bool()).unwrap_or(false);
    let include: Vec<String> = args
        .get("include")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let algorithm = match opt_str(args, "algorithm").as_deref() {
        None | Some("") | Some("sha256") | Some("sha-256") => HashAlgorithm::Sha256,
        Some("sha1") | Some("sha-1") => HashAlgorithm::Sha1,
        Some("crc32") | Some("crc-32") | Some("crc") => HashAlgorithm::Crc32,
        Some(other) => {
            return Err(format!(
                "unknown hash algorithm '{other}' (expected sha256, sha1, or crc32)"
            ))
        }
    };
    let opts = HashOptions {
        password: opt_str(args, "password"),
        algorithm,
        include,
        match_mode: if exact { MatchMode::Exact } else { MatchMode::Auto },
    };
    let report = hash(path, &opts, None).map_err(|e| e.to_string())?;
    jsonify(&report)
}


fn parse_level(s: Option<&str>) -> Level {
    match s {
        Some("store") => Level::Store,
        Some("fast") => Level::Fast,
        Some("best") | Some("max") => Level::Best,
        _ => Level::Default,
    }
}

fn parse_format(s: &str) -> Result<Format, String> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "zip" => Format::Zip,
        "7z" | "sevenz" => Format::SevenZ,
        "tar" => Format::Tar,
        "tar.gz" | "tgz" => Format::TarGz,
        "tar.bz2" | "tbz2" => Format::TarBz2,
        "tar.xz" | "txz" => Format::TarXz,
        "tar.zst" | "tzst" => Format::TarZst,
        "tar.lz4" | "tlz4" => Format::TarLz4,
        "gz" => Format::Gz,
        "bz2" => Format::Bz2,
        "xz" => Format::Xz,
        "zst" => Format::Zst,
        "lz4" => Format::Lz4,
        other => return Err(format!("unknown format '{other}'")),
    })
}

fn format_from_name(name: &str) -> Option<Format> {
    detect_by_extension(&name.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use ziplark_core::{create, CreateOptions, Format, Level};

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ziplark-mcp-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// An archive with `n` files spread over `n/10` directories.
    fn archive_with(n: usize, name: &str) -> (PathBuf, PathBuf) {
        let root = tmpdir(name);
        let src = root.join("src");
        for i in 0..n {
            let d = src.join(format!("d{:03}", i / 10));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(format!("f{i:05}.txt")), b"x").unwrap();
        }
        let out = root.join("a.zip");
        create(
            &out,
            std::slice::from_ref(&src),
            &CreateOptions {
                format: Format::Zip,
                level: Level::Fast,
                password: None,
                split_size: None,
            },
            None,
        )
        .unwrap();
        (root, out)
    }

    fn list_call(path: &std::path::Path, extra: Value) -> Value {
        let mut args = json!({ "path": path.to_str().unwrap() });
        if let Some(map) = extra.as_object() {
            for (k, v) in map {
                args[k] = v.clone();
            }
        }
        serde_json::from_str(&call_list(&args).unwrap()).unwrap()
    }

    #[test]
    fn list_is_paged_by_default_and_reports_the_true_total() {
        let (_root, zip) = archive_with(500, "paged");
        let v = list_call(&zip, json!({}));
        assert_eq!(v["returned"], json!(LIST_DEFAULT_LIMIT));
        assert!(v["total_entries"].as_u64().unwrap() > LIST_DEFAULT_LIMIT as u64);
        assert_eq!(v["truncated"], json!(true));
        assert_eq!(v["next_offset"], json!(LIST_DEFAULT_LIMIT));
        assert!(v["hint"].is_string());
        // The shape of the archive is summarised even though it is truncated.
        assert!(!v["top_level"].as_array().unwrap().is_empty());
    }

    #[test]
    fn paging_walks_every_entry_exactly_once() {
        let (_root, zip) = archive_with(120, "walk");
        let total = list_call(&zip, json!({}))["matched_entries"].as_u64().unwrap() as usize;

        let mut seen: Vec<String> = Vec::new();
        let mut offset = 0u64;
        loop {
            let v = list_call(&zip, json!({ "offset": offset, "limit": 25 }));
            for e in v["entries"].as_array().unwrap() {
                seen.push(e["path"].as_str().unwrap().to_string());
            }
            match v["next_offset"].as_u64() {
                Some(n) => offset = n,
                None => break,
            }
        }
        assert_eq!(seen.len(), total);
        let mut uniq = seen.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), total, "paging returned duplicates");
    }

    #[test]
    fn limit_is_clamped_so_a_caller_cannot_flood_itself() {
        let (_root, zip) = archive_with(30, "clamp");
        let v = list_call(&zip, json!({ "limit": 1_000_000 }));
        assert!(v["returned"].as_u64().unwrap() <= LIST_MAX_LIMIT as u64);
        // Below the cap the caller still gets exactly what it asked for.
        let v = list_call(&zip, json!({ "limit": 5 }));
        assert_eq!(v["returned"], json!(5));
    }

    #[test]
    fn include_filters_before_paging() {
        let (_root, zip) = archive_with(200, "filter");
        let v = list_call(&zip, json!({ "include": ["*/d001/*"] }));
        let n = v["matched_entries"].as_u64().unwrap();
        assert!(n > 0 && n < v["total_entries"].as_u64().unwrap());
        for e in v["entries"].as_array().unwrap() {
            assert!(e["path"].as_str().unwrap().contains("/d001/"));
        }
        assert_eq!(v["returned"].as_u64().unwrap(), n.min(LIST_DEFAULT_LIMIT as u64));
    }

    #[test]
    fn dirs_flag_selects_files_or_directories() {
        let (_root, zip) = archive_with(30, "dirs");
        let files = list_call(&zip, json!({ "dirs": false, "limit": LIST_MAX_LIMIT }));
        let dirs = list_call(&zip, json!({ "dirs": true, "limit": LIST_MAX_LIMIT }));
        assert!(files["entries"].as_array().unwrap().iter().all(|e| e["is_dir"] == json!(false)));
        assert!(dirs["entries"].as_array().unwrap().iter().all(|e| e["is_dir"] == json!(true)));
        assert!(files["matched_entries"].as_u64().unwrap() >= 30);
    }

    #[test]
    fn offset_past_the_end_is_empty_not_an_error() {
        let (_root, zip) = archive_with(10, "past-end");
        let v = list_call(&zip, json!({ "offset": 10_000 }));
        assert_eq!(v["returned"], json!(0));
        assert_eq!(v["truncated"], json!(false));
        assert_eq!(v["next_offset"], Value::Null);
    }

    #[test]
    fn write_tools_are_hidden_without_allow_write() {
        let names: Vec<String> = tool_defs(false)
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert!(names.contains(&"ziplark_list".to_string()));
        assert!(!names.contains(&"ziplark_extract".to_string()));
        assert!(!names.contains(&"ziplark_create".to_string()));
        assert!(tool_defs(true).len() > names.len());
    }

    #[test]
    fn calling_a_write_tool_without_allow_write_is_a_tool_error() {
        let req = json!({ "id": 1, "method": "tools/call",
            "params": { "name": "ziplark_extract", "arguments": { "path": "x", "dest": "y" } } });
        let resp = handle(&req, false).unwrap();
        assert_eq!(resp["result"]["isError"], json!(true));
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("--allow-write"), "unhelpful message: {text}");
    }

    #[test]
    fn summary_descends_past_a_single_root_directory() {
        let (_root, zip) = archive_with(300, "summary");
        let v = list_call(&zip, json!({ "limit": 1 }));
        let groups = v["top_level"].as_array().unwrap();
        // Everything lives under src/, so a depth-1 summary would be one useless
        // group; the summary must go deeper than that.
        assert!(groups.len() > 1, "summary did not descend: {groups:?}");
        assert!(groups[0]["prefix"].as_str().unwrap().contains('/'));
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../ziplark-core/tests/fixtures")
            .join(name)
    }

    fn call(name: &str, args: Value) -> Value {
        let req = json!({ "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": args } });
        let resp = handle(&req, true).unwrap();
        let text = resp["result"]["content"][0]["text"].as_str().unwrap().to_string();
        assert_eq!(resp["result"]["isError"], json!(false), "{text}");
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn listing_a_volume_set_reports_its_volumes() {
        // Any volume opens the set, so an agent handed `part3` sees the whole
        // archive and which files make it up.
        let v = call(
            "ziplark_list",
            json!({ "path": fixture("multi.part3.rar").to_str().unwrap() }),
        );
        assert_eq!(v["total_entries"], json!(5));
        assert_eq!(v["volumes"].as_array().unwrap().len(), 3);
        assert!(v["missing_volume"].is_null());
        assert!(v["path"].as_str().unwrap().ends_with("multi.part1.rar"));
    }

    #[test]
    fn a_solid_archive_with_a_comment_says_so() {
        let v = call(
            "ziplark_info",
            json!({ "path": fixture("solid.rar").to_str().unwrap() }),
        );
        assert_eq!(v["attributes"]["solid"], json!(true));
        assert_eq!(v["attributes"]["recovery_record"], json!(true));
        assert!(v["comment"].as_str().unwrap().contains("Ziplark test fixture"));
    }

    #[test]
    fn exact_selection_extracts_only_what_was_named() {
        let dest = tmpdir("mcp-exact");
        let v = call(
            "ziplark_extract",
            json!({
                "path": fixture("multi.part1.rar").to_str().unwrap(),
                "dest": dest.to_str().unwrap(),
                "include": ["tree/docs/readme.txt"],
                "exact": true
            }),
        );
        assert_eq!(v["files_written"], json!(1));
        assert!(dest.join("tree/docs/readme.txt").exists());
        assert!(!dest.join("tree/big.bin").exists());
    }

    #[test]
    fn a_damaged_archive_reports_what_it_could_not_extract() {
        let dest = tmpdir("mcp-damaged");
        // Without keep_broken the tool errors rather than half-succeeding.
        let req = json!({ "id": 1, "method": "tools/call", "params": {
            "name": "ziplark_extract",
            "arguments": { "path": fixture("damaged.rar").to_str().unwrap(),
                           "dest": dest.to_str().unwrap() } } });
        let resp = handle(&req, true).unwrap();
        assert_eq!(resp["result"]["isError"], json!(true));

        let v = call(
            "ziplark_extract",
            json!({
                "path": fixture("damaged.rar").to_str().unwrap(),
                "dest": tmpdir("mcp-salvage").to_str().unwrap(),
                "keep_broken": true
            }),
        );
        assert_eq!(v["files_written"], json!(2));
        assert_eq!(v["failed_count"], json!(1));
        assert!(v["hint"].as_str().unwrap().contains("could not be read"));
    }

    #[test]
    fn notifications_get_no_response() {
        assert!(handle(&json!({ "method": "notifications/initialized" }), false).is_none());
    }

    #[test]
    fn read_tool_returns_utf8_content_without_extracting() {
        let v = call(
            "ziplark_read",
            json!({
                "path": fixture("multi.part1.rar").to_str().unwrap(),
                "entry": "tree/docs/readme.txt",
            }),
        );
        assert_eq!(v["path"], json!("tree/docs/readme.txt"));
        assert_eq!(v["is_binary"], json!(false));
        assert_eq!(v["truncated"], json!(false));
        assert!(!v["text"].as_str().unwrap().is_empty());
    }

    #[test]
    fn add_tool_appends_files_when_allow_write_is_set() {
        let dir = tmpdir("mcp-add");
        let f1 = dir.join("a.txt");
        let f2 = dir.join("b.txt");
        std::fs::write(&f1, b"alpha").unwrap();
        std::fs::write(&f2, b"bravo").unwrap();
        let archive = dir.join("out.zip");

        let req_create = json!({
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "ziplark_create",
                "arguments": {
                    "output": archive.to_str().unwrap(),
                    "inputs": [f1.to_str().unwrap()]
                }
            }
        });
        let resp_create = handle(&req_create, true).unwrap();
        assert_ne!(resp_create["result"]["isError"], json!(true));

        let req_add = json!({
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "ziplark_add",
                "arguments": {
                    "archive": archive.to_str().unwrap(),
                    "inputs": [f2.to_str().unwrap()]
                }
            }
        });
        let resp_add = handle(&req_add, true).unwrap();
        assert_ne!(resp_add["result"]["isError"], json!(true));

        let listed = call("ziplark_list", json!({ "path": archive.to_str().unwrap() }));
        assert_eq!(listed["total_entries"], json!(2));
    }

    #[test]
    fn grep_remove_and_convert_tools_work_end_to_end() {
        let dir = tmpdir("mcp-v050");
        let f1 = dir.join("hello.rs");
        let f2 = dir.join("notes.txt");
        std::fs::write(&f1, b"fn main() {\n    println!(\"MagicToken\");\n}\n").unwrap();
        std::fs::write(&f2, b"keep this\nmagicTOKEN in notes\n").unwrap();
        let zip_path = dir.join("code.zip");

        call(
            "ziplark_create",
            json!({
                "output": zip_path.to_str().unwrap(),
                "inputs": [f1.to_str().unwrap(), f2.to_str().unwrap()]
            }),
        );

        // 1. ziplark_grep works in read-only mode (allow_write = false)
        let grep_req = json!({
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "ziplark_grep",
                "arguments": {
                    "path": zip_path.to_str().unwrap(),
                    "pattern": "magictoken",
                    "case_insensitive": true
                }
            }
        });
        let grep_resp = handle(&grep_req, false).unwrap();
        assert_eq!(grep_resp["result"]["isError"], json!(false));
        let grep_val: Value =
            serde_json::from_str(grep_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(grep_val["files_matched"], json!(2));
        assert_eq!(grep_val["matches"].as_array().unwrap().len(), 2);

        // 2. ziplark_remove deletes an entry from the archive
        let rm_val = call(
            "ziplark_remove",
            json!({
                "archive": zip_path.to_str().unwrap(),
                "include": ["notes.txt"],
                "exact": true
            }),
        );
        assert_eq!(rm_val["entries_removed"], json!(1));
        assert_eq!(rm_val["entries_remaining"], json!(1));

        // 3. ziplark_convert converts the .zip into a .tar.zst
        let tzst_path = dir.join("code.tar.zst");
        let conv_val = call(
            "ziplark_convert",
            json!({
                "source": zip_path.to_str().unwrap(),
                "output": tzst_path.to_str().unwrap(),
                "level": "fast"
            }),
        );
        assert_eq!(conv_val["entries_converted"], json!(1));
        assert!(tzst_path.exists());
    }

    #[test]
    fn diff_hash_rename_and_split_work_end_to_end() {
        let dir = tmpdir("mcp-v060");
        let f1 = dir.join("alpha.txt");
        let f2 = dir.join("beta.txt");
        std::fs::write(&f1, b"line1\nline2\n").unwrap();
        std::fs::write(&f2, b"unchanged\n").unwrap();
        let left_zip = dir.join("left.zip");
        call(
            "ziplark_create",
            json!({
                "output": left_zip.to_str().unwrap(),
                "inputs": [f1.to_str().unwrap(), f2.to_str().unwrap()]
            }),
        );

        // Create right archive with modified alpha.txt and renamed beta.txt -> gamma.txt
        std::fs::write(&f1, b"line1\nline2_mod\n").unwrap();
        let right_zip = dir.join("right.zip");
        call(
            "ziplark_create",
            json!({
                "output": right_zip.to_str().unwrap(),
                "inputs": [f1.to_str().unwrap(), f2.to_str().unwrap()]
            }),
        );
        let rn_val = call(
            "ziplark_rename",
            json!({
                "archive": right_zip.to_str().unwrap(),
                "from": "beta.txt",
                "to": "gamma.txt"
            }),
        );
        assert_eq!(rn_val["entries_renamed"], json!(1));

        // 1. ziplark_diff works in read-only mode
        let diff_req = json!({
            "id": 20,
            "method": "tools/call",
            "params": {
                "name": "ziplark_diff",
                "arguments": {
                    "left": left_zip.to_str().unwrap(),
                    "right": right_zip.to_str().unwrap(),
                    "content": true
                }
            }
        });
        let diff_resp = handle(&diff_req, false).unwrap();
        assert_eq!(diff_resp["result"]["isError"], json!(false));
        let diff_val: Value =
            serde_json::from_str(diff_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(diff_val["added"], json!(1));
        assert_eq!(diff_val["removed"], json!(1));
        assert_eq!(diff_val["modified"], json!(1));

        // 2. ziplark_hash works in read-only mode
        let hash_req = json!({
            "id": 21,
            "method": "tools/call",
            "params": {
                "name": "ziplark_hash",
                "arguments": {
                    "path": right_zip.to_str().unwrap(),
                    "algorithm": "sha256"
                }
            }
        });
        let hash_resp = handle(&hash_req, false).unwrap();
        assert_eq!(hash_resp["result"]["isError"], json!(false));
        let hash_val: Value =
            serde_json::from_str(hash_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(hash_val["files_hashed"], json!(2));
        assert_eq!(hash_val["entries"].as_array().unwrap().len(), 2);
    }
}
