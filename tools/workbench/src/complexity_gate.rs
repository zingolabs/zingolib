use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::test_placement;

pub const BINARY: &str = "complexity-gate";

const TOOL: &str = "rust-code-analysis-cli";
const TOOL_VERSION: &str = "0.0.25";
const VERSION_FLAG: &str = "--version";
const INSTALL_FLAG: &str = "--install";
const HELP_FLAG: &str = "--help";
const SHORT_HELP_FLAG: &str = "-h";
const BASE_FLAG: &str = "--base";
const RUSTFLAGS: &str = "RUSTFLAGS";
const NO_FLAGS: &str = "";

const CEILING: f64 = 25.0;

const PATH_FLAG: &str = "-p";
const METRICS_FLAG: &str = "-m";
const FORMAT_FLAG: &str = "-O";
const JSON_FORMAT: &str = "json";

const FUNCTION_KIND: &str = "function";
const ANONYMOUS: &str = "<anonymous>";
const RUST_SUFFIX: &str = ".rs";

#[derive(Debug, PartialEq)]
enum Rejection {
    Unrunnable(Vec<String>),
    NotPinned(String),
    ToolFailed(String),
    Regressions(Vec<String>),
}

from_diagnostics!(Rejection::Unrunnable);

impl Rejection {
    fn lines(self) -> Vec<String> {
        match self {
            Rejection::Unrunnable(lines) => lines,
            Rejection::NotPinned(installed) => vec![format!(
                "{installed}, and the gate pins {TOOL} {TOOL_VERSION}; run `{}`",
                gate_command(INSTALL_FLAG)
            )],
            Rejection::ToolFailed(failure) => vec![failure],
            Rejection::Regressions(lines) => lines,
        }
    }
}

fn gate_command(flag: &str) -> String {
    format!("cargo run --manifest-path tools/workbench/Cargo.toml --bin {BINARY} -- {flag}")
}

/// - Runs `rust-code-analysis-cli --version` as a child process and waits for it.
fn installed_version() -> Result<String, Vec<String>> {
    crate::stdout_of(TOOL, &[VERSION_FLAG])
        .map(|version| version.trim().to_string())
        .map_err(|_| {
            vec![
                format!("{TOOL} is not installed"),
                format!("install it with `{}`", gate_command(INSTALL_FLAG)),
            ]
        })
}

fn pinned() -> Result<(), Rejection> {
    let installed = installed_version()?;
    if installed == format!("{TOOL} {TOOL_VERSION}") {
        Ok(())
    } else {
        Err(Rejection::NotPinned(installed))
    }
}

/// - Runs `rust-code-analysis-cli --version` as a child process and waits for it.
/// - Unless that is the pinned version, runs `cargo install --force` for the pinned
///   binary with empty `RUSTFLAGS`, which overwrites it under the cargo home.
fn install() -> Result<(), Rejection> {
    if pinned().is_ok() {
        return Ok(());
    }
    crate::run_streaming(
        crate::CARGO,
        &[
            "install",
            TOOL,
            "--version",
            TOOL_VERSION,
            "--locked",
            "--force",
        ],
        &[(RUSTFLAGS, NO_FLAGS)],
    )?;
    Ok(())
}

#[derive(serde::Deserialize)]
struct Space {
    name: String,
    kind: String,
    #[serde(default)]
    start_line: usize,
    #[serde(default)]
    spaces: Vec<Space>,
    #[serde(default)]
    metrics: Option<Metrics>,
}

#[derive(serde::Deserialize)]
struct Metrics {
    cognitive: Cognitive,
}

#[derive(serde::Deserialize)]
struct Cognitive {
    sum: f64,
}

type Key = (String, String);
type Complexities = BTreeMap<Key, Vec<f64>>;

const SPACE_SEPARATOR: &str = "::";

const IMPL_KIND: &str = "impl";
const BODY_OPEN: char = '{';
const FIRST_LINE: usize = 1;

fn impl_header(code: &str, start_line: usize) -> Option<String> {
    let from = code
        .lines()
        .skip(start_line.checked_sub(FIRST_LINE)?)
        .collect::<Vec<_>>()
        .join(" ");
    let head = from.split(BODY_OPEN).next()?;
    let keyword = head.find(IMPL_KIND)?;
    Some(
        head[keyword..]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn space_name(code: &str, space: &Space) -> String {
    Some(space)
        .filter(|space| space.kind == IMPL_KIND)
        .and_then(|space| impl_header(code, space.start_line))
        .unwrap_or_else(|| space.name.clone())
}

fn leaves(file: &str, code: &str, enclosing: &[String], space: &Space, out: &mut Complexities) {
    let mut path = enclosing.to_vec();
    path.push(space_name(code, space));
    if space.kind == FUNCTION_KIND && space.name != ANONYMOUS {
        if let Some(metrics) = &space.metrics {
            out.entry((file.to_string(), path.join(SPACE_SEPARATOR)))
                .or_default()
                .push(metrics.cognitive.sum);
        }
    }
    for child in &space.spaces {
        leaves(file, code, &path, child, out);
    }
}

/// - Runs `rust-code-analysis-cli -p <src> -m -O json` as a child process in `.`, with
///   stderr inherited, and waits for it.
/// - Reads each measured file through [`parsed`].
fn measure(src: &Path) -> Result<Complexities, Rejection> {
    let src_arg = src.to_string_lossy().to_string();
    let args = [PATH_FLAG, &src_arg, METRICS_FLAG, FORMAT_FLAG, JSON_FORMAT];
    let finished = crate::finished_in(Path::new("."), TOOL, &args, &[])?;
    if !finished.status.success() {
        return Err(Rejection::ToolFailed(format!(
            "`{TOOL} {}` failed ({})",
            args.join(" "),
            finished.status
        )));
    }
    parsed(&finished.stdout, src)
}

/// - Reads each file that `stdout` names under `src`.
fn parsed(stdout: &str, src: &Path) -> Result<Complexities, Rejection> {
    let mut complexities = Complexities::new();
    for line in stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let file: Space = serde_json::from_str(line)
            .map_err(|error| Rejection::ToolFailed(format!("{TOOL} output: {error}")))?;
        let relative = Path::new(&file.name)
            .strip_prefix(src)
            .map_err(|_| {
                Rejection::ToolFailed(format!(
                    "{TOOL} measured {}, which is not under {}",
                    file.name,
                    src.display()
                ))
            })?
            .to_string_lossy()
            .to_string();
        let code = test_placement::code_only(&crate::read(Path::new(&file.name))?);
        for child in &file.spaces {
            leaves(&relative, &code, &[], child, &mut complexities);
        }
    }
    for values in complexities.values_mut() {
        values.sort_by(|left, right| right.total_cmp(left));
    }
    Ok(complexities)
}

#[derive(Debug, PartialEq)]
struct Touched {
    before: Option<String>,
    after: Option<String>,
    measured: String,
}

const FIELD_END: char = '\0';
const ADDED: &str = "A";
const DELETED: &str = "D";
const RENAMED: char = 'R';
const COPIED: char = 'C';

fn touched(name_status: &str) -> Result<Vec<Touched>, Rejection> {
    let mut fields = name_status
        .split(FIELD_END)
        .filter(|field| !field.is_empty());
    let mut all = Vec::new();
    while let Some(status) = fields.next() {
        let mut path = || {
            fields.next().map(str::to_string).ok_or_else(|| {
                Rejection::ToolFailed(format!("git diff status {status} names no path"))
            })
        };
        let before = if status.starts_with([RENAMED, COPIED]) {
            Some(path()?)
        } else {
            None
        };
        let measured = path()?;
        all.push(Touched {
            before: before.or_else(|| (status != ADDED).then(|| measured.clone())),
            after: (status != DELETED).then(|| measured.clone()),
            measured,
        });
    }
    Ok(all)
}

/// - Runs `git ls-files --others --exclude-standard -z` in `root`.
fn untracked(root: &Path) -> Result<Vec<Touched>, Rejection> {
    let listed = crate::git_in(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    Ok(listed
        .split(FIELD_END)
        .filter(|path| !path.is_empty())
        .map(|path| Touched {
            before: None,
            after: Some(path.to_string()),
            measured: path.to_string(),
        })
        .collect())
}

/// - Runs `git diff --name-status --find-renames -z` in `root` against `merge_base`.
/// - Runs `git ls-files` in `root` through [`untracked`].
fn changed_rust_files(root: &Path, merge_base: &str) -> Result<Vec<Touched>, Rejection> {
    let diff = crate::git_in(
        root,
        &["diff", "--name-status", "--find-renames", "-z", merge_base],
    )?;
    Ok(touched(&diff)?
        .into_iter()
        .chain(untracked(root)?)
        .filter(|file| file.measured.ends_with(RUST_SUFFIX))
        .filter(|file| !is_test_path(&file.measured))
        .collect())
}

fn is_test_path(path: &str) -> bool {
    crate::dupes_gate::EXCLUDE
        .iter()
        .any(|pattern| path.contains(pattern))
}

/// - Creates the parent directory of `file`.
/// - Writes `contents` to `file`.
fn store(file: &Path, contents: String) -> Result<(), Rejection> {
    crate::create_parent(file)?;
    crate::write(file, test_placement::without_test_modules(&contents))?;
    Ok(())
}

/// - Runs `git show <merge_base>:<path>` in `root` for each of `changed` that existed at
///   `merge_base`, under the path it had there.
/// - Writes each file under `dest` at the path the working tree gives it.
fn before_snapshot(
    root: &Path,
    merge_base: &str,
    changed: &[Touched],
    dest: &Path,
) -> Result<(), Rejection> {
    crate::fresh_dir(dest)?;
    for file in changed {
        if let Some(path) = &file.before {
            let spec = format!("{merge_base}:{path}");
            let contents = crate::git_in(root, &["show", &spec])?;
            store(&dest.join(&file.measured), contents)?;
        }
    }
    Ok(())
}

/// - Reads each of `changed` that the working tree under `root` still holds.
/// - Writes each file under `dest` at its own relative path.
fn after_snapshot(root: &Path, changed: &[Touched], dest: &Path) -> Result<(), Rejection> {
    crate::fresh_dir(dest)?;
    for file in changed {
        if let Some(path) = &file.after {
            let contents = crate::read(&root.join(path))?;
            store(&dest.join(&file.measured), contents)?;
        }
    }
    Ok(())
}

fn grew_past_ceiling(old_value: f64, new_value: f64) -> bool {
    new_value > old_value && new_value > CEILING
}

fn departed(before: &Complexities, after: &Complexities) -> Vec<f64> {
    let mut values: Vec<f64> = before
        .iter()
        .flat_map(|(key, old_values)| {
            let kept = after.get(key).map(Vec::len).unwrap_or_default();
            old_values.iter().skip(kept).copied()
        })
        .collect();
    values.sort_by(|left, right| right.total_cmp(left));
    values
}

fn unpaid_arrivals(mut arrived: Vec<(&Key, f64)>, departed: &[f64]) -> Vec<String> {
    arrived.sort_by(|(_, left), (_, right)| right.total_cmp(left));
    arrived
        .into_iter()
        .enumerate()
        .filter_map(
            |(rank, ((file, name), new_value))| match departed.get(rank) {
                Some(&old_value) if grew_past_ceiling(old_value, new_value) => Some(format!(
                    "{file}:{name} is new at cognitive complexity {new_value:.0}, above the \
                     {old_value:.0} of the function it replaces (ceiling {CEILING:.0})"
                )),
                None if new_value > CEILING => Some(format!(
                    "{file}:{name} is new at cognitive complexity {new_value:.0} \
                     (ceiling {CEILING:.0})"
                )),
                _ => None,
            },
        )
        .collect()
}

fn regressions(before: &Complexities, after: &Complexities) -> Vec<String> {
    let mut lines = Vec::new();
    let mut arrived = Vec::new();
    for (key, new_values) in after {
        let (file, name) = key;
        let old_values = before.get(key).map(Vec::as_slice).unwrap_or_default();
        for (rank, &new_value) in new_values.iter().enumerate() {
            match old_values.get(rank) {
                Some(&old_value) if grew_past_ceiling(old_value, new_value) => {
                    lines.push(format!(
                        "{file}:{name} cognitive complexity {old_value:.0} -> {new_value:.0} \
                         (ceiling {CEILING:.0})"
                    ));
                }
                Some(_) => {}
                None => arrived.push((key, new_value)),
            }
        }
    }
    lines.extend(unpaid_arrivals(arrived, &departed(before, after)));
    lines
}

/// - Writes both snapshots under `before_dir` and `after_dir`.
/// - Runs the pinned tool over each snapshot through [`measure`].
fn measured_regressions(
    root: &Path,
    merge_base: &str,
    changed: &[Touched],
    before_dir: &Path,
    after_dir: &Path,
) -> Result<Vec<String>, Rejection> {
    before_snapshot(root, merge_base, changed, before_dir)?;
    after_snapshot(root, changed, after_dir)?;
    Ok(regressions(&measure(before_dir)?, &measure(after_dir)?))
}

static SCRATCH_CALLS: AtomicU64 = AtomicU64::new(0);

fn scratch_name(label: &str) -> String {
    let call = SCRATCH_CALLS.fetch_add(1, Ordering::Relaxed);
    format!("complexity-gate-{label}-{}-{call}", std::process::id())
}

/// - Runs every child process that [`gate_in`] runs.
/// - Creates and removes two scratch directories under the system temp directory.
fn gate(root: &Path, base: &str) -> Result<(), Rejection> {
    gate_in(root, base, &std::env::temp_dir())
}

/// - Runs `rust-code-analysis-cli --version` through [`pinned`].
/// - Runs `git merge-base`, `git diff`, and `git ls-files` in `root`.
/// - Creates two directories under `scratch`, fills them through
///   [`measured_regressions`], and removes them.
fn gate_in(root: &Path, base: &str, scratch: &Path) -> Result<(), Rejection> {
    pinned()?;
    let merge_base = crate::merge_base(root, base)?;
    let changed = changed_rust_files(root, &merge_base)?;
    if changed.is_empty() {
        return Ok(());
    }
    let before_dir = scratch.join(scratch_name("before"));
    let after_dir = scratch.join(scratch_name("after"));
    let outcome = measured_regressions(root, &merge_base, &changed, &before_dir, &after_dir);
    let _ = std::fs::remove_dir_all(&before_dir);
    let _ = std::fs::remove_dir_all(&after_dir);
    let violations = outcome?;
    if violations.is_empty() {
        Ok(())
    } else {
        Err(Rejection::Regressions(violations))
    }
}

/// - Writes the usage text to stdout.
fn print_usage() {
    println!("usage: {BINARY} [{BASE_FLAG} <ref>] [{INSTALL_FLAG}]");
    println!();
    println!(
        "Measures the cognitive complexity of every function a branch touches, before \
         and after, and rejects one that grows past {CEILING:.0} — clippy's own \
         `cognitive_complexity` default threshold. A function nobody touched is never \
         measured, so existing debt never blocks an unrelated change."
    );
    println!();
    println!(
        "  {BASE_FLAG} <ref>   compare against <ref> instead of {}",
        crate::DEFAULT_BASE
    );
    println!("  {INSTALL_FLAG}      install the pinned {TOOL}");
}

/// - Runs the gate against `root`, or installs the pinned tool when `args` is
///   `--install`, or prints usage when `args` asks for help.
pub fn dispatch(root: &Path, args: &[String]) -> Result<(), Vec<String>> {
    if args
        .iter()
        .any(|arg| arg == HELP_FLAG || arg == SHORT_HELP_FLAG)
    {
        print_usage();
        return Ok(());
    }
    if args.iter().any(|arg| arg == INSTALL_FLAG) {
        return install().map_err(Rejection::lines);
    }
    let base = crate::flag_value(args, BASE_FLAG)?
        .unwrap_or(crate::DEFAULT_BASE)
        .to_string();
    gate(root, &base).map_err(Rejection::lines)
}

/// - Reads the process arguments.
/// - Exits the process through [`crate::run`].
pub fn main() -> ! {
    crate::dispatch_from_root(BINARY, dispatch)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "src/lib.rs";
    const GATE_WORKFLOW: &str = ".github/workflows/complexity-delta.yaml";
    const PULL_REQUEST_WORKFLOW: &str = ".github/workflows/ci-pr.yaml";
    const CHECK_NAME: &str = "Complexity delta";

    fn read_root(relative: &str) -> Result<String, Vec<String>> {
        crate::read(&crate::repo_root()?.join(relative))
    }

    fn nested_ifs(name: &str, depth: usize) -> String {
        let mut body = String::from("let mut total = x;\n");
        for level in 0..depth {
            body.push_str(&"    ".repeat(level + 1));
            body.push_str(&format!("if total > {level} {{\n"));
            body.push_str(&"    ".repeat(level + 2));
            body.push_str("total += 1;\n");
        }
        for level in (0..depth).rev() {
            body.push_str(&"    ".repeat(level + 1));
            body.push_str("}\n");
        }
        body.push_str("    total\n");
        format!("pub fn {name}(x: i32) -> i32 {{\n    {body}}}\n")
    }

    const UNDER_CEILING: usize = 6;
    const OVER_CEILING: usize = 7;

    /// - Creates a scratch git repository and commits `before` in it.
    /// - Overwrites the committed file with `after` in the working tree.
    fn delta(
        name: &str,
        before: &str,
        after: &str,
    ) -> Result<(crate::ScratchDir, String), Vec<String>> {
        let dir = crate::scratch_dir(&format!("complexity-gate-{name}"))?;
        crate::create_parent(&dir.join(SOURCE))?;
        crate::write(&dir.join(SOURCE), before)?;
        crate::hermetic_git(&dir, &["init", "-q"])?;
        crate::configure_hermetic_git(&dir)?;
        crate::hermetic_git(&dir, &["add", "."])?;
        crate::hermetic_git(&dir, &["commit", "-q", "-m", "before"])?;
        let base = crate::hermetic_git(&dir, &["rev-parse", "HEAD"])?;
        crate::write(&dir.join(SOURCE), after)?;
        Ok((dir, base))
    }

    #[test]
    fn a_touched_function_that_crosses_the_ceiling_is_rejected() -> Result<(), Vec<String>> {
        let (dir, base) = delta(
            "crosses",
            &nested_ifs("probe", UNDER_CEILING),
            &nested_ifs("probe", OVER_CEILING),
        )?;
        assert!(matches!(gate(&dir, &base), Err(Rejection::Regressions(_))));
        Ok(())
    }

    #[test]
    fn a_touched_function_that_stays_under_the_ceiling_is_not_rejected() -> Result<(), Vec<String>>
    {
        let (dir, base) = delta(
            "under",
            &nested_ifs("probe", 2),
            &nested_ifs("probe", UNDER_CEILING),
        )?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    #[test]
    fn a_new_function_over_the_ceiling_is_rejected() -> Result<(), Vec<String>> {
        let (dir, base) = delta(
            "new-function",
            "pub fn untouched() {}\n",
            &format!(
                "pub fn untouched() {{}}\n\n{}",
                nested_ifs("fresh", OVER_CEILING)
            ),
        )?;
        assert!(matches!(gate(&dir, &base), Err(Rejection::Regressions(_))));
        Ok(())
    }

    #[test]
    fn a_new_function_under_the_ceiling_is_not_rejected() -> Result<(), Vec<String>> {
        let (dir, base) = delta(
            "new-small-function",
            "pub fn untouched() {}\n",
            &format!(
                "pub fn untouched() {{}}\n\n{}",
                nested_ifs("fresh", UNDER_CEILING)
            ),
        )?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    #[test]
    fn a_function_already_over_the_ceiling_that_gets_worse_is_rejected() -> Result<(), Vec<String>>
    {
        let (dir, base) = delta(
            "worse",
            &nested_ifs("probe", OVER_CEILING),
            &nested_ifs("probe", OVER_CEILING + 1),
        )?;
        assert!(matches!(gate(&dir, &base), Err(Rejection::Regressions(_))));
        Ok(())
    }

    #[test]
    fn a_function_already_over_the_ceiling_that_improves_is_not_rejected() -> Result<(), Vec<String>>
    {
        let (dir, base) = delta(
            "improves",
            &nested_ifs("probe", OVER_CEILING + 1),
            &nested_ifs("probe", OVER_CEILING),
        )?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    #[test]
    fn an_unchanged_function_in_a_touched_file_is_not_rejected() -> Result<(), Vec<String>> {
        let before = format!(
            "pub fn touched() {{}}\n\n{}",
            nested_ifs("legacy", OVER_CEILING)
        );
        let after = format!(
            "pub fn touched() {{ let _ = 1; }}\n\n{}",
            nested_ifs("legacy", OVER_CEILING)
        );
        let (dir, base) = delta("untouched-function", &before, &after)?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    #[test]
    fn a_file_the_branch_deletes_is_not_rejected() -> Result<(), Vec<String>> {
        let (dir, base) = delta("deleted", &nested_ifs("probe", OVER_CEILING), "ignored\n")?;
        std::fs::remove_file(dir.join(SOURCE)).map_err(|error| vec![format!("{error}")])?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    const MOVED_SOURCE: &str = "src/moved.rs";
    const SMALL: usize = 1;
    const FOREIGN_UNIT: &str = r#"{"name":"/elsewhere/src/lib.rs","kind":"unit","spaces":[]}"#;
    const MEASURED_DIR: &str = "/measured";
    const NOT_UTF8_SOURCE: &[u8] = b"// \xff\npub fn probe() {}\n";

    fn in_impl(owner: &str, function: &str) -> String {
        format!("pub struct {owner};\nimpl {owner} {{\n{function}}}\n")
    }

    fn in_module(function: &str) -> String {
        format!("mod other {{\n{function}}}\n")
    }

    #[test]
    fn a_renamed_file_that_holds_old_debt_is_not_rejected() -> Result<(), Vec<String>> {
        let legacy = nested_ifs("legacy", OVER_CEILING);
        let (dir, base) = delta("renamed-file", &legacy, &legacy)?;
        crate::hermetic_git(&dir, &["mv", SOURCE, MOVED_SOURCE])?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    #[test]
    fn a_function_that_grows_in_a_renamed_file_is_rejected() -> Result<(), Vec<String>> {
        let (dir, base) = delta(
            "renamed-and-grown",
            &nested_ifs("probe", OVER_CEILING),
            &nested_ifs("probe", OVER_CEILING),
        )?;
        crate::hermetic_git(&dir, &["mv", SOURCE, MOVED_SOURCE])?;
        crate::write(
            &dir.join(MOVED_SOURCE),
            nested_ifs("probe", OVER_CEILING + 1),
        )?;
        assert!(matches!(gate(&dir, &base), Err(Rejection::Regressions(_))));
        Ok(())
    }

    #[test]
    fn an_untouched_method_is_not_rejected_when_its_namesake_is_removed() -> Result<(), Vec<String>>
    {
        let kept = in_impl("A", &nested_ifs("new", OVER_CEILING));
        let before = format!("{kept}{}", in_impl("B", &nested_ifs("new", SMALL)));
        let (dir, base) = delta("namesake-removed", &before, &kept)?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    #[test]
    fn a_method_that_grows_beside_a_namesake_is_rejected() -> Result<(), Vec<String>> {
        let namesake = in_impl("B", &nested_ifs("probe", SMALL));
        let before = format!(
            "{}{namesake}",
            in_impl("A", &nested_ifs("probe", UNDER_CEILING))
        );
        let after = format!(
            "{}{namesake}",
            in_impl("A", &nested_ifs("probe", OVER_CEILING))
        );
        let (dir, base) = delta("namesake-grows", &before, &after)?;
        assert!(matches!(gate(&dir, &base), Err(Rejection::Regressions(_))));
        Ok(())
    }

    #[test]
    fn a_duplicate_name_that_grows_past_the_ceiling_is_rejected() -> Result<(), Vec<String>> {
        let namesake = in_module(&nested_ifs("probe", UNDER_CEILING));
        let before = format!("{}{namesake}", nested_ifs("probe", UNDER_CEILING));
        let after = format!("{}{namesake}", nested_ifs("probe", OVER_CEILING));
        let (dir, base) = delta("duplicate-grows", &before, &after)?;
        assert!(matches!(gate(&dir, &base), Err(Rejection::Regressions(_))));
        Ok(())
    }

    #[test]
    fn duplicate_names_that_trade_places_are_not_rejected() -> Result<(), Vec<String>> {
        let before = format!(
            "{}{}",
            nested_ifs("probe", OVER_CEILING),
            in_module(&nested_ifs("probe", SMALL))
        );
        let after = format!(
            "{}{}",
            nested_ifs("probe", SMALL),
            in_module(&nested_ifs("probe", OVER_CEILING))
        );
        let (dir, base) = delta("duplicates-trade", &before, &after)?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    #[test]
    fn a_unit_outside_the_measured_directory_fails_the_tool() {
        assert!(matches!(
            parsed(FOREIGN_UNIT, Path::new(MEASURED_DIR)),
            Err(Rejection::ToolFailed(_))
        ));
    }

    #[test]
    fn a_changed_file_that_cannot_be_read_stops_the_gate() -> Result<(), Vec<String>> {
        let (dir, base) = delta("unreadable", "pub fn probe() {}\n", "ignored\n")?;
        crate::write(&dir.join(SOURCE), NOT_UTF8_SOURCE)?;
        assert!(matches!(gate(&dir, &base), Err(Rejection::Unrunnable(_))));
        Ok(())
    }

    const READABLE_SOURCE: &str = "pub fn probe() {}\n";
    const ADDED_SOURCE: &str = "src/added.rs";
    const ADDED_FILE_TEST: &str =
        "complexity_gate::tests::an_added_file_under_the_ceiling_is_not_rejected";
    const EXACT_FLAG: &str = "--exact";

    #[test]
    fn a_merge_base_file_that_cannot_be_read_stops_the_gate() -> Result<(), Vec<String>> {
        let (dir, _) = delta("unreadable-base", READABLE_SOURCE, READABLE_SOURCE)?;
        crate::write(&dir.join(SOURCE), NOT_UTF8_SOURCE)?;
        crate::hermetic_git(&dir, &["commit", "-q", "-a", "-m", "unreadable"])?;
        let base = crate::hermetic_git(&dir, &["rev-parse", "HEAD"])?;
        crate::write(&dir.join(SOURCE), READABLE_SOURCE)?;
        assert!(matches!(gate(&dir, &base), Err(Rejection::Unrunnable(_))));
        Ok(())
    }

    #[test]
    fn an_added_file_under_the_ceiling_is_not_rejected() -> Result<(), Vec<String>> {
        let (dir, base) = delta("added-file", READABLE_SOURCE, READABLE_SOURCE)?;
        crate::write(&dir.join(ADDED_SOURCE), nested_ifs("fresh", UNDER_CEILING))?;
        crate::hermetic_git(&dir, &["add", ADDED_SOURCE])?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    #[test]
    fn an_untracked_file_over_the_ceiling_is_rejected() -> Result<(), Vec<String>> {
        let (dir, base) = delta("untracked-file", READABLE_SOURCE, READABLE_SOURCE)?;
        crate::write(&dir.join(ADDED_SOURCE), nested_ifs("fresh", OVER_CEILING))?;
        assert!(matches!(gate(&dir, &base), Err(Rejection::Regressions(_))));
        Ok(())
    }

    #[test]
    fn a_stopped_gate_leaves_no_scratch_directory() -> Result<(), Vec<String>> {
        let (dir, base) = delta("stopped-gate", READABLE_SOURCE, READABLE_SOURCE)?;
        crate::write(&dir.join(SOURCE), NOT_UTF8_SOURCE)?;
        let scratch = crate::scratch_dir("complexity-gate-stopped-scratch")?;
        assert!(matches!(
            gate_in(&dir, &base, &scratch),
            Err(Rejection::Unrunnable(_))
        ));
        let left = std::fs::read_dir(&*scratch)
            .map_err(|error| vec![format!("{}: {error}", scratch.display())])?
            .count();
        assert_eq!(left, 0);
        Ok(())
    }

    #[test]
    fn a_function_in_an_inline_test_module_is_not_measured() -> Result<(), Vec<String>> {
        let after = format!(
            "{READABLE_SOURCE}{}",
            in_test_module(&nested_ifs("helper", OVER_CEILING))
        );
        let (dir, base) = delta("inline-test-module", READABLE_SOURCE, &after)?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    #[test]
    fn a_function_after_an_inline_test_module_is_measured() -> Result<(), Vec<String>> {
        let after = format!(
            "{}{}",
            in_test_module(READABLE_SOURCE),
            nested_ifs("shipped", OVER_CEILING)
        );
        let (dir, base) = delta("after-test-module", READABLE_SOURCE, &after)?;
        assert!(matches!(gate(&dir, &base), Err(Rejection::Regressions(_))));
        Ok(())
    }

    fn in_test_module(function: &str) -> String {
        format!("#[cfg(test)]\nmod tests {{\n{function}}}\n")
    }

    fn in_trait_impl(implemented: &str, function: &str) -> String {
        format!("impl {implemented} for Owner {{\n{function}}}\n")
    }

    #[test]
    fn a_renamed_function_that_holds_old_debt_is_not_rejected() -> Result<(), Vec<String>> {
        let (dir, base) = delta(
            "renamed-function",
            &nested_ifs("old_name", OVER_CEILING),
            &nested_ifs("new_name", OVER_CEILING),
        )?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    #[test]
    fn a_renamed_function_that_grows_is_rejected() -> Result<(), Vec<String>> {
        let (dir, base) = delta(
            "renamed-function-grows",
            &nested_ifs("old_name", OVER_CEILING),
            &nested_ifs("new_name", OVER_CEILING + 1),
        )?;
        assert!(matches!(gate(&dir, &base), Err(Rejection::Regressions(_))));
        Ok(())
    }

    #[test]
    fn a_function_moved_to_another_file_is_not_rejected() -> Result<(), Vec<String>> {
        let legacy = nested_ifs("legacy", OVER_CEILING);
        let (dir, base) = delta("moved-function", &legacy, READABLE_SOURCE)?;
        crate::write(&dir.join(ADDED_SOURCE), &legacy)?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    #[test]
    fn a_trait_impl_that_grows_is_rejected_though_its_sibling_shrinks() -> Result<(), Vec<String>> {
        let before = format!(
            "{}{}",
            in_trait_impl("Alpha", &nested_ifs("probe", OVER_CEILING)),
            in_trait_impl("Beta", &nested_ifs("probe", SMALL))
        );
        let after = format!(
            "{}{}",
            in_trait_impl("Alpha", &nested_ifs("probe", SMALL)),
            in_trait_impl("Beta", &nested_ifs("probe", OVER_CEILING))
        );
        let (dir, base) = delta("sibling-impls", &before, &after)?;
        assert!(matches!(gate(&dir, &base), Err(Rejection::Regressions(_))));
        Ok(())
    }

    #[test]
    fn the_gate_writes_nothing_to_stderr_for_an_added_file() -> Result<(), Vec<String>> {
        let test_binary = std::env::current_exe()
            .map_err(|error| vec![format!("cannot locate the test binary: {error}")])?;
        let inner = std::process::Command::new(test_binary)
            .args([EXACT_FLAG, ADDED_FILE_TEST])
            .stdout(std::process::Stdio::null())
            .output()
            .map_err(|error| vec![format!("cannot rerun the test binary: {error}")])?;
        assert!(inner.status.success());
        assert_eq!(inner.stderr, Vec::<u8>::new());
        Ok(())
    }

    #[test]
    fn a_non_rust_change_is_not_rejected() -> Result<(), Vec<String>> {
        let (dir, base) = delta(
            "no-rust-change",
            "pub fn probe() {}\n",
            "pub fn probe() {}\n",
        )?;
        crate::write(&dir.join("README.md"), "before\n")?;
        crate::hermetic_git(&dir, &["add", "README.md"])?;
        crate::hermetic_git(&dir, &["commit", "-q", "-m", "add readme"])?;
        crate::write(&dir.join("README.md"), "after\n")?;
        assert_eq!(gate(&dir, &base), Ok(()));
        Ok(())
    }

    #[test]
    fn the_gate_workflow_filters_no_path() -> Result<(), Vec<String>> {
        let workflow = read_root(GATE_WORKFLOW)?;
        let keys: Vec<&str> = workflow.lines().map(str::trim).collect();
        assert!(keys.contains(&"pull_request:"));
        assert!(!keys.contains(&"paths:"));
        assert!(!keys.contains(&"paths-ignore:"));
        Ok(())
    }

    #[test]
    fn a_job_in_the_gate_workflow_reports_the_required_check_name() -> Result<(), Vec<String>> {
        let name = format!("name: {CHECK_NAME}");
        assert!(read_root(GATE_WORKFLOW)?
            .lines()
            .any(|line| line.starts_with(char::is_whitespace) && line.trim() == name));
        Ok(())
    }

    #[test]
    fn the_pull_request_workflow_carries_no_gate() -> Result<(), Vec<String>> {
        let workflow = read_root(PULL_REQUEST_WORKFLOW)?;
        assert!(!workflow.contains(BINARY));
        assert!(!workflow.contains(CHECK_NAME));
        Ok(())
    }

    #[test]
    fn the_gate_passes_on_this_checkout() -> Result<(), Vec<String>> {
        assert_eq!(gate(&crate::repo_root()?, crate::DEFAULT_BASE), Ok(()));
        Ok(())
    }
}
