use std::{
    cmp::Reverse,
    collections::BTreeSet,
    fs,
    io::{self, Write},
    path::Path,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail};
use globset::GlobBuilder;
use grep_printer::{StandardBuilder, SummaryBuilder, SummaryKind};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder};
use ignore::{WalkBuilder, types::TypesBuilder};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Grant, resolve_scoped_path, sensitive_dirs};

const MAX_GLOB: usize = 500;
const MAX_GREP: usize = 200;

fn scoped_walk(root: &Path, scope: &Path, follow: bool, include_generated: bool) -> WalkBuilder {
    let scope = scope.to_owned();
    let protected = sensitive_dirs();
    let mut walker = WalkBuilder::new(root);
    walker.follow_links(follow).sort_by_file_path(Path::cmp);
    walker.filter_entry(move |entry| {
        let path = entry.path();
        if !include_generated
            && entry.depth() != 0
            && entry.file_type().is_some_and(|t| t.is_dir())
            && matches!(
                entry.file_name().to_str(),
                Some(
                    ".git"
                        | "node_modules"
                        | "target"
                        | ".next"
                        | "dist"
                        | "__pycache__"
                        | ".venv"
                        | "venv"
                )
            )
        {
            return false;
        }
        // Validate the resolved destination even for descendants reached through an alias.
        let real = if follow {
            let Ok(real) = path.canonicalize() else {
                return false;
            };
            real
        } else {
            path.to_owned()
        };
        real.starts_with(&scope)
            && !protected
                .iter()
                .any(|p| real.starts_with(p) && !scope.starts_with(p))
    });
    walker
}

fn glob_files(
    root: &Path,
    scope: &Path,
    pattern: &str,
    limit: usize,
    include_generated: bool,
    follow: bool,
) -> Result<(Vec<String>, bool)> {
    let pattern = pattern.trim().replace('\\', "/");
    let pattern = pattern.trim_start_matches("./");
    let glob = GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()?
        .compile_matcher();
    let basename = !pattern.contains('/');
    let mut walker = scoped_walk(root, scope, follow, include_generated);
    walker.standard_filters(false);
    let mut newest = BTreeSet::new();
    let mut truncated = false;
    for entry in walker.build().flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = entry.path().strip_prefix(root)?;
        if glob.is_match(rel) || (basename && glob.is_match(entry.file_name())) {
            let mtime = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            newest.insert((Reverse(mtime), rel.to_string_lossy().replace('\\', "/")));
            if newest.len() > limit.clamp(1, MAX_GLOB) {
                newest.pop_last();
                truncated = true;
            }
        }
    }
    Ok((
        newest.into_iter().map(|(_, path)| path).collect(),
        truncated,
    ))
}

pub fn run_glob(root: &Path, pattern: &str, limit: usize) -> Result<Vec<String>> {
    let root = fs::canonicalize(root)?;
    Ok(glob_files(&root, &root, pattern, limit, false, false)?.0)
}

fn search_root(grant: &Grant, args: &Value) -> Result<std::path::PathBuf> {
    let root = resolve_scoped_path(grant, args["path"].as_str().unwrap_or(""), false)?;
    if !root.starts_with(&grant.root) {
        bail!("search path must be inside the workspace");
    }
    Ok(root)
}

pub(super) fn handle_glob(grant: &Grant, args: &Value) -> Result<Value> {
    let pattern = args["pattern"]
        .as_str()
        .filter(|p| !p.trim().is_empty())
        .context("pattern is required")?;
    let root = search_root(grant, args)?;
    anyhow::ensure!(root.is_dir(), "Glob path must be a directory");
    let (matches, truncated) = glob_files(
        &root,
        &grant.root,
        pattern,
        args["limit"].as_u64().unwrap_or(200) as usize,
        args["include_generated"].as_bool().unwrap_or(false),
        args["follow_symlinks"].as_bool().unwrap_or(false),
    )?;
    let mut text = if matches.is_empty() {
        "No files matched.".to_owned()
    } else {
        matches.join("\n")
    };
    if truncated {
        text.push_str("\n[… more files matched; narrow the pattern]");
    }
    Ok(json!({ "text": text, "matches": matches, "truncated": truncated }))
}

#[derive(Default, Deserialize)]
struct GrepOptions {
    pattern: String,
    glob: Option<String>,
    #[serde(rename = "type")]
    file_type: Option<String>,
    #[serde(default, rename = "-i", alias = "ignore_case")]
    ignore_case: bool,
    #[serde(rename = "-n")]
    line_numbers: Option<bool>,
    #[serde(default, rename = "-o")]
    only_matching: bool,
    #[serde(default)]
    multiline: bool,
    #[serde(default, rename = "-C", alias = "context")]
    context: usize,
    #[serde(rename = "-A")]
    after: Option<usize>,
    #[serde(rename = "-B")]
    before: Option<usize>,
    output_mode: Option<String>,
    #[serde(alias = "limit")]
    head_limit: Option<usize>,
    #[serde(default)]
    offset: usize,
}

// The ripgrep printers may write a line in several pieces. Skip and limit complete
// output lines across all files, without retaining skipped pages in memory.
struct Page {
    skip: usize,
    remaining: usize,
    bytes: Vec<u8>,
    total_lines: usize,
}

impl Write for Page {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            let newline = part.ends_with(b"\n");
            self.total_lines += usize::from(newline);
            if self.skip > 0 {
                self.skip -= usize::from(newline);
            } else if self.remaining > 0 {
                self.bytes.extend_from_slice(part);
                self.remaining -= usize::from(newline);
            }
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn grep_files(root: &Path, scope: &Path, opts: GrepOptions) -> Result<Value> {
    let start = Instant::now();
    let mode = opts.output_mode.as_deref().unwrap_or("content");
    let summary = match mode {
        "content" => None,
        "files_with_matches" => Some(SummaryKind::PathWithMatch),
        "count" => Some(SummaryKind::Count),
        _ => bail!("invalid output_mode"),
    };
    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(opts.ignore_case)
        .multi_line(true)
        .dot_matches_new_line(opts.multiline)
        .line_terminator((!opts.multiline).then_some(b'\n'))
        .build(&opts.pattern)?;
    let mut searcher = SearcherBuilder::new()
        .multi_line(opts.multiline)
        .heap_limit(Some(64 * 1024 * 1024))
        .before_context(opts.before.unwrap_or(opts.context).min(10))
        .after_context(opts.after.unwrap_or(opts.context).min(10))
        .line_number(opts.line_numbers.unwrap_or(true))
        .binary_detection(BinaryDetection::quit(0))
        .build();
    let mut walker = scoped_walk(root, scope, false, true);
    let mut types = TypesBuilder::new();
    if let Some(kind) = opts.file_type {
        types.add_defaults().select(&kind);
    }
    // -g is a traversal override. Apply the file type separately so a
    // whitelisted glob cannot short-circuit the type filter.
    let types = types.build()?;
    if let Some(glob) = opts.glob {
        let mut overrides = ignore::overrides::OverrideBuilder::new(root);
        overrides.add(&glob)?;
        walker.overrides(overrides.build()?);
    }
    let limit = match opts.head_limit {
        Some(0) => MAX_GREP,
        other => other.unwrap_or(100).min(MAX_GREP),
    };
    let mut page = Page {
        skip: opts.offset,
        remaining: limit,
        bytes: vec![],
        total_lines: 0,
    };
    let mut matched_files = 0usize;
    let mut count = 0u64;
    let mut timed_out = false;
    for entry in walker.build() {
        if start.elapsed() >= Duration::from_secs(30) {
            timed_out = true;
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(err)
                if err
                    .io_error()
                    .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied) =>
            {
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        if types.matched(path, false).is_ignore() {
            continue;
        }
        let label = if path == root {
            Path::new(path.file_name().context("file name required")?)
        } else {
            path.strip_prefix(root)?
        };
        let result = if let Some(kind) = summary {
            let mut printer = SummaryBuilder::new()
                .kind(kind)
                .path(true)
                .exclude_zero(true)
                .stats(mode == "count")
                .build_no_color(&mut page);
            let mut sink = printer.sink_with_path(&matcher, label);
            let result = searcher.search_path(&matcher, path, &mut sink);
            if let Some(stats) = sink.stats().filter(|_| sink.has_match()) {
                matched_files += 1;
                count += if searcher.multi_line_with_matcher(&matcher) {
                    stats.matches()
                } else {
                    stats.matched_lines()
                };
            }
            result
        } else {
            let mut printer = StandardBuilder::new()
                .path(true)
                .only_matching(opts.only_matching)
                .max_columns(Some(4096))
                .max_columns_preview(true)
                .build_no_color(&mut page);
            searcher.search_path(&matcher, path, printer.sink_with_path(&matcher, label))
        };
        if result
            .as_ref()
            .is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
            && path != root
        {
            continue;
        }
        result.with_context(|| format!("search {}", path.display()))?;
    }
    let mut text = String::from_utf8_lossy(&page.bytes)
        .trim_end_matches('\n')
        .to_owned();
    let more = page.total_lines > opts.offset.saturating_add(limit);
    if text.is_empty() {
        text = if page.total_lines == 0 {
            "No matches found.".into()
        } else {
            format!("No results at offset {}.", opts.offset)
        };
    }
    let mut reply = json!({"mode": mode, "appliedOffset": opts.offset, "appliedLimit": limit, "timedOut": timed_out});
    let totals = match mode {
        "count" => {
            reply["numFiles"] = json!(matched_files);
            reply["numMatches"] = json!(count);
            format!("{count} matches in {matched_files} files")
        }
        "files_with_matches" => {
            reply["totalFiles"] = json!(page.total_lines);
            format!("{} matching files", page.total_lines)
        }
        _ => {
            reply["totalLines"] = json!(page.total_lines);
            format!("{} result lines", page.total_lines)
        }
    };
    if more || opts.offset > 0 {
        text.push_str(&format!("\n[{totals}]"));
    }
    if more {
        text.push_str(&format!(
            "\n[… continue with offset={}]",
            opts.offset.saturating_add(limit)
        ));
    }
    if timed_out {
        text.push_str("\n[Search timed out. Results and totals are partial.]");
    }
    reply["text"] = json!(text);
    Ok(reply)
}

pub fn run_grep(
    root: &Path,
    pattern: &str,
    glob: Option<&str>,
    ignore_case: bool,
    output_mode: &str,
    context_lines: usize,
    limit: usize,
) -> Result<String> {
    let root = fs::canonicalize(root)?;
    let result = grep_files(
        &root,
        &root,
        GrepOptions {
            pattern: pattern.into(),
            glob: glob.map(str::to_owned),
            ignore_case,
            output_mode: Some(output_mode.into()),
            context: context_lines,
            head_limit: Some(limit),
            ..Default::default()
        },
    )?;
    Ok(result["text"].as_str().unwrap_or_default().to_owned())
}

pub(super) fn handle_grep(grant: &Grant, args: &Value) -> Result<Value> {
    let opts: GrepOptions = serde_json::from_value(args.clone())?;
    if opts.pattern.is_empty() {
        bail!("pattern is required");
    }
    grep_files(&search_root(grant, args)?, &grant.root, opts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_workspace::{
        issue_grant, lookup_grant, revoke_thread_grants, tests::temp_dir,
    };

    #[test]
    fn grep_inputs_and_pages_work_on_the_project_device() {
        let root = temp_dir("grep");
        let token = issue_grant(9011, &root, "read_only", "runner").unwrap();
        let grant = lookup_grant(&token).unwrap();
        fs::write(root.join("a.rs"), "before\nFIRST\nsecond\nafter\ntail\n").unwrap();
        fs::write(root.join("b.rs"), "first\nsecond\n").unwrap();
        fs::write(root.join("b.txt"), "first\nsecond\n").unwrap();
        let query = |args: Value| {
            handle_grep(&grant, &args).unwrap()["text"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let mut args = json!({"pattern":"first.*second","multiline":true,"-i":true,"type":"rust","glob":"*.*","-B":1,"-A":2});
        let all = query(args.clone());
        for line in [
            "a.rs-1-before",
            "a.rs:2:FIRST",
            "a.rs:3:second",
            "a.rs-4-after",
            "a.rs-5-tail",
            "b.rs:1:first",
        ] {
            assert!(all.contains(line), "{all}");
        }
        assert!(!all.contains("b.txt"));
        args["head_limit"] = json!(2);
        assert!(query(args.clone()).contains("continue with offset=2"));
        args["offset"] = json!(2);
        assert_eq!(query(args.clone()).lines().next(), all.lines().nth(2));
        assert_eq!(
            query(json!({"pattern":"ir","path":"b.rs","-o":true,"-n":false})),
            "b.rs:ir"
        );
        assert_eq!(
            query(json!({"pattern":"second","type":"rust","output_mode":"count"})),
            "a.rs:1\nb.rs:1"
        );
        assert_eq!(
            query(
                json!({"pattern":"second","type":"rust","output_mode":"files_with_matches","offset":1})
            ),
            "b.rs\n[2 matching files]"
        );
        let counts = handle_grep(&grant, &json!({"pattern":"second","type":"rust","output_mode":"count","offset":1,"head_limit":1})).unwrap();
        assert_eq!(counts["numMatches"], 2);
        assert_eq!(counts["numFiles"], 2);
        assert!(counts["text"].as_str().unwrap().starts_with("b.rs:1"));
        assert!(handle_grep(&grant, &json!({"pattern":"[invalid"})).is_err());
        assert!(handle_grep(&grant, &json!({"pattern":"x","type":"no_such_type"})).is_err());
        revoke_thread_grants(9011);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn glob_generated_directories_and_scoped_symlinks() {
        let root = temp_dir("glob");
        let token = issue_grant(9012, &root, "read_only", "runner").unwrap();
        let grant = lookup_grant(&token).unwrap();
        for dir in ["src", "dist", "node_modules", "target"] {
            fs::create_dir(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("a.ts"), "").unwrap();
        }
        let mut args = json!({"pattern":"**/[ab].{ts,js}"});
        assert_eq!(
            handle_glob(&grant, &args).unwrap()["matches"],
            json!(["src/a.ts"])
        );
        args["include_generated"] = json!(true);
        assert_eq!(
            handle_glob(&grant, &args).unwrap()["matches"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let other = temp_dir("external-link");
            fs::write(other.join("a.ts"), "").unwrap();
            symlink(&other, root.join("outside")).unwrap();
            symlink(root.join("src"), root.join("inside")).unwrap();
            symlink(&root, root.join("src/loop")).unwrap();
            args["follow_symlinks"] = json!(true);
            let text = handle_glob(&grant, &args).unwrap()["text"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(text.contains("inside/a.ts"), "{text}");
            assert!(!text.contains("outside") && !text.contains("loop"));
            fs::remove_dir_all(other).unwrap();
        }
        revoke_thread_grants(9012);
        fs::remove_dir_all(root).unwrap();
    }
}
