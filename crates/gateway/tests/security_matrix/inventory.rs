//! The route inventory, read from the routers' own source: every `.route(`
//! call in the gateway and auth crates (the edge) and in the three sidecars
//! (what the catch-all proxies forward to). Nothing here is hand-kept, so a
//! route added to any router shows up in the matrix and fails it until the
//! policy table has a row for it.
//!
//! A sidecar that builds its router from its table in
//! `crates/emerald-contracts/src/routes.rs` is read from that table (and from
//! any `.route(` it still has beside it); older commits have only the calls.
//!
//! A reader of source text, not of axum: a router written in a shape it does
//! not understand is an error, never a silent gap.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Surface {
    /// Served by the gateway itself (gateway and auth routers).
    Edge,
    MediaCore,
    Transcoder,
    Iptv,
}

impl Surface {
    pub fn name(self) -> &'static str {
        match self {
            Surface::Edge => "edge",
            Surface::MediaCore => "media-core",
            Surface::Transcoder => "transcoder",
            Surface::Iptv => "iptv",
        }
    }

    fn crates(self) -> &'static [&'static str] {
        match self {
            Surface::Edge => &["gateway", "auth"],
            Surface::MediaCore => &["media-core"],
            Surface::Transcoder => &["transcoder"],
            Surface::Iptv => &["iptv"],
        }
    }
}

impl Surface {
    /// The sidecar's table in emerald-contracts' routes.rs.
    fn table(self) -> Option<&'static str> {
        match self {
            Surface::Edge => None,
            Surface::MediaCore => Some("MEDIA_ROUTES"),
            Surface::Transcoder => Some("TRANSCODE_ROUTES"),
            Surface::Iptv => Some("IPTV_ROUTES"),
        }
    }
}

const TABLES: &str = "crates/emerald-contracts/src/routes.rs";

/// The table's rows, `Id = Get "/path",`; None when there is no such table.
fn table_routes(root: &Path, surface: Surface, problems: &mut Vec<String>) -> Option<Vec<Route>> {
    let text = std::fs::read_to_string(root.join(TABLES)).ok()?;
    let text = production_part(&text);
    let start = text.find(&format!(", {} {{", surface.table()?))?;
    let mut out = vec![];
    for (i, line) in text[start..].lines().enumerate().skip(1) {
        let line = line.trim();
        if line.starts_with('}') {
            break;
        }
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        let at = text[..start].matches('\n').count() + 1 + i;
        let row = line.split_once(" = ").and_then(|(_, rhs)| {
            let (method, path) = rhs.split_once(' ')?;
            let (path, _) = string_literal(path)?;
            let method = method.to_uppercase();
            METHODS
                .contains(&method.to_lowercase().as_str())
                .then_some((method, path))
        });
        match row {
            Some((method, path)) => out.push(Route {
                surface,
                method,
                path,
                file: TABLES.into(),
                line: at,
            }),
            None => problems.push(format!("{TABLES}:{at}: not a table row: {line}")),
        }
    }
    Some(out)
}

pub const SURFACES: [Surface; 4] = [
    Surface::Edge,
    Surface::MediaCore,
    Surface::Transcoder,
    Surface::Iptv,
];

/// One method of one `.route(` call. `method` is an HTTP method, `ANY`
/// (`any(..)`), or `*` (a method router's `.fallback(..)`: every method the
/// route does not name).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Route {
    pub surface: Surface,
    pub method: String,
    pub path: String,
    /// Repository-relative source file and line of the `.route(` call.
    pub file: String,
    pub line: usize,
}

impl Route {
    pub fn key(&self) -> String {
        format!("{} {} {}", self.surface.name(), self.method, self.path)
    }
}

/// The repository root, from any workspace crate's manifest dir.
pub fn repo_root(manifest_dir: &str) -> PathBuf {
    Path::new(manifest_dir)
        .ancestors()
        .find(|p| p.join("Cargo.lock").is_file() && p.join("crates").is_dir())
        .expect("workspace root above the crate")
        .to_path_buf()
}

/// Every route of `surface`, or the list of things the reader could not
/// understand (a non-literal path, an unknown method builder): the suite
/// fails on those rather than silently skipping a route.
pub fn routes(root: &Path, surface: Surface) -> Result<Vec<Route>, Vec<String>> {
    let mut out = vec![];
    let mut problems = vec![];
    let table = table_routes(root, surface, &mut problems);
    let tabled = table.is_some();
    out.extend(table.unwrap_or_default());
    for krate in surface.crates() {
        let src = root.join("crates").join(krate).join("src");
        let mut files = vec![];
        walk(&src, &mut files);
        files.sort();
        for file in files {
            if is_test_file(&file) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let rel = file
                .strip_prefix(root)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            parse_file(surface, tabled, &rel, &text, &mut out, &mut problems);
        }
    }
    if problems.is_empty() {
        out.sort();
        out.dedup_by(|a, b| a.surface == b.surface && a.method == b.method && a.path == b.path);
        Ok(out)
    } else {
        Err(problems)
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Files that are test code by the repository's naming.
fn is_test_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let in_tests_dir = path.components().any(|c| {
        // The live start benchmark: the gateway's route-table test fails
        // if its module is ever compiled outside tests.
        [
            "tests",
            "testsupport",
            "livestart_bench",
            "livestart_bench.rs",
        ]
        .iter()
        .any(|t| c.as_os_str() == *t)
    });
    in_tests_dir
        || matches!(
            name,
            "tests.rs" | "testutil.rs" | "testsupport.rs" | "testpanel.rs" | "fake.rs"
        )
        || name.ends_with("goldens.rs")
        || name.ends_with("_test.rs")
        || name.ends_with("_tests.rs")
}

/// The file up to its first inline `#[cfg(test)] mod x {`.
fn production_part(text: &str) -> &str {
    let mut at = 0;
    while let Some(i) = text[at..].find("#[cfg(test)]") {
        let start = at + i;
        let rest = &text[start + "#[cfg(test)]".len()..];
        let next = rest.trim_start();
        let line = next.lines().next().unwrap_or("");
        if line.contains("mod ") && line.trim_end().ends_with('{') {
            return &text[..start];
        }
        at = start + 1;
    }
    text
}

const METHODS: &[&str] = &[
    "get", "post", "put", "delete", "patch", "head", "options", "any",
];

fn parse_file(
    surface: Surface,
    tabled: bool,
    rel: &str,
    full: &str,
    out: &mut Vec<Route>,
    problems: &mut Vec<String>,
) {
    let text = production_part(full);
    if !text.contains(".route(") {
        for bad in [".route_service(", ".nest_service("] {
            if text.contains(bad) {
                problems.push(format!("{rel}: `{bad}` is not understood by the inventory"));
            }
        }
        return;
    }
    for bad in [".route_service(", ".nest_service("] {
        if text.contains(bad) {
            problems.push(format!("{rel}: `{bad}` is not understood by the inventory"));
        }
    }
    // `let read = || get(read);`: a local alias for a method builder.
    let mut aliases: Vec<(String, String)> = vec![];
    for (i, _) in text.match_indices("let ") {
        let stmt = &text[i + 4..];
        let Some((name, rhs)) = stmt.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let rhs = rhs.trim_start();
        if let Some(body) = rhs.strip_prefix("||") {
            let callee: String = body
                .trim_start()
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':')
                .collect();
            let callee = callee.rsplit("::").next().unwrap_or("").to_string();
            if METHODS.contains(&callee.as_str())
                && !name.is_empty()
                && name.chars().all(|c| c.is_alphanumeric() || c == '_')
            {
                aliases.push((name.to_string(), callee));
            }
        }
    }
    // `.nest("/prefix", x)`: routes outside the builder chain that holds the
    // nest call live under the prefix.
    let nests: Vec<(usize, String)> = text
        .match_indices(".nest(")
        .filter_map(|(i, _)| {
            let (lit, _) = string_literal(&text[i + ".nest(".len()..])?;
            Some((i, lit))
        })
        .collect();
    if text.matches(".nest(").count() != nests.len() || nests.len() > 1 {
        problems.push(format!(
            "{rel}: expected at most one `.nest(\"literal\", ..)` per router file"
        ));
        return;
    }
    let nest = nests.first().map(|(at, prefix)| {
        let chain_start = text[..*at].rfind("Router::new()").unwrap_or(0);
        let chain_end = text[*at..].find(';').map_or(text.len(), |e| at + e);
        (chain_start, chain_end, prefix.clone())
    });

    for (i, _) in text.match_indices(".route(") {
        let line = text[..i].matches('\n').count() + 1;
        let args_at = i + ".route(".len();
        let Some(args) = balanced(&text[args_at..]) else {
            problems.push(format!("{rel}:{line}: unbalanced `.route(`"));
            continue;
        };
        // The one loop that mounts the table's rows.
        if tabled && args.trim_start().starts_with("r.path,") {
            continue;
        }
        let Some((path, after)) = string_literal(args) else {
            problems.push(format!("{rel}:{line}: route path is not a string literal"));
            continue;
        };
        let handlers = args[after..].trim_start().trim_start_matches(',');
        let methods = method_names(handlers, &aliases);
        if methods.is_empty() {
            problems.push(format!(
                "{rel}:{line}: no method builder recognised for {path}"
            ));
            continue;
        }
        let path = match &nest {
            Some((start, end, prefix)) if !(i > *start && i < *end) => format!("{prefix}{path}"),
            _ => path,
        };
        for m in methods {
            match m {
                Ok(method) => out.push(Route {
                    surface,
                    method,
                    path: path.clone(),
                    file: rel.to_string(),
                    line,
                }),
                Err(unknown) => problems.push(format!(
                    "{rel}:{line}: unknown method builder `{unknown}` on {path}"
                )),
            }
        }
    }
}

/// The text up to the parenthesis closing an already-open one.
fn balanced(s: &str) -> Option<&str> {
    let (mut depth, mut in_str, mut esc) = (1usize, false, false);
    for (i, c) in s.char_indices() {
        if in_str {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[..i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// A leading `"literal"` (no escapes expected in a route path) and the
/// offset just past it.
fn string_literal(s: &str) -> Option<(String, usize)> {
    let trimmed = s.trim_start();
    let lead = s.len() - trimmed.len();
    let body = trimmed.strip_prefix('"')?;
    let end = body.find('"')?;
    let lit = &body[..end];
    if lit.contains('\\') {
        return None;
    }
    Some((lit.to_string(), lead + 1 + end + 1))
}

/// The top-level calls of `get(a).post(b).fallback(c)`.
fn method_names(handlers: &str, aliases: &[(String, String)]) -> Vec<Result<String, String>> {
    let mut names = vec![];
    let (mut depth, mut ident) = (0usize, String::new());
    for c in handlers.chars() {
        match c {
            '(' => {
                if depth == 0 && !ident.is_empty() {
                    names.push(std::mem::take(&mut ident));
                }
                depth += 1;
            }
            ')' => depth = depth.saturating_sub(1),
            c if depth == 0 && (c.is_alphanumeric() || c == '_') => ident.push(c),
            _ if depth == 0 => ident.clear(),
            _ => {}
        }
    }
    names
        .into_iter()
        .map(|n| {
            let n = aliases
                .iter()
                .find(|(alias, _)| *alias == n)
                .map_or(n, |(_, to)| to.clone());
            match n.as_str() {
                "any" => Ok("ANY".to_string()),
                "fallback" => Ok("*".to_string()),
                m if METHODS.contains(&m) => Ok(m.to_uppercase()),
                _ => Err(n),
            }
        })
        .collect()
}
