//! `cargo xtask quality`: structural quality gates over the maintained source
//! (`src` and `scripts`, tests included): module boundaries, duplication and
//! per-function complexity. The limits and boundaries come from design.md's
//! code quality boundaries. They are not to be raised or relaxed and there is
//! no suppression or baseline mechanism. Full reports go to `target/quality`.

use std::{
    collections::HashSet, fmt::Write as _, fs, path::Path, process::ExitCode, time::Instant,
};

use anyhow::{Context, Result, bail};
use archaven::{Access, Archaven, Rule};
use big_code_analysis::{FuncSpace, MetricsOptions, Source, SpaceKind, analyze, get_from_ext};

const SOURCE_ROOTS: [&str; 2] = ["src", "scripts"];
const SOURCE_EXTENSIONS: [&str; 4] = ["rs", "cjs", "js", "sh"];
const MAX_COMPLEXITY: u64 = 15;
const MAX_DUPLICATED_LINE_PERCENT: f64 = 5.0;
/// Lines of a failing report echoed to the terminal; the file has all of it.
const ECHOED_LINES: usize = 40;

/// What a check measured and whether it is within its limit.
struct Outcome {
    summary: String,
    details: String,
    passed: bool,
}

fn main() -> Result<ExitCode> {
    // Paths below are relative to the workspace root wherever cargo was run.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("workspace root")?;
    std::env::set_current_dir(root).with_context(|| format!("enter {}", root.display()))?;
    fs::create_dir_all("target/quality").context("create target/quality")?;

    let mut all_passed = true;
    for (name, check) in [
        ("architecture", architecture as fn() -> Result<Outcome>),
        ("duplication", duplication),
        ("complexity", complexity),
    ] {
        let started = Instant::now();
        let outcome = check().with_context(|| format!("{name} check could not run"))?;
        let report = format!("target/quality/{name}.txt");
        fs::write(&report, format!("{}\n{}", outcome.summary, outcome.details))
            .with_context(|| format!("write {report}"))?;
        let status = if outcome.passed { "ok  " } else { "FAIL" };
        println!(
            "{status} {name}: {} ({:.1}s)",
            outcome.summary,
            started.elapsed().as_secs_f32()
        );
        if !outcome.passed {
            all_passed = false;
            outcome
                .details
                .lines()
                .take(ECHOED_LINES)
                .for_each(|line| println!("  {line}"));
            println!("  full report: {report}");
        }
    }
    Ok(if all_passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn collect_sources(dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            collect_sources(&path, out)?;
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| SOURCE_EXTENSIONS.contains(&e))
        {
            out.push(path.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

fn maintained_sources() -> Result<Vec<String>> {
    let mut files = Vec::new();
    for root in SOURCE_ROOTS {
        collect_sources(Path::new(root), &mut files)?;
    }
    files.sort();
    Ok(files)
}

/// Forbids code in `from` (each module and everything under it) from using
/// anything inside `to`. Targets are only ever written `module::item`; a bare
/// identifier equal to a module name is a local variable (`agent`, `inference`),
/// so it must not count as a use of that module.
fn forbid(name: &str, from: &[&str], to: &[&str], because: &str) -> Rule {
    let targets: Vec<String> = to.iter().map(|m| format!("{m}::**")).collect();
    let mut rule = Rule::new().named(name);
    for source in from
        .iter()
        .flat_map(|m| [m.to_string(), format!("{m}::**")])
    {
        rule = rule.deny(
            Access::from(source)
                .to_any(targets.clone())
                .because(because),
        );
    }
    rule
}

fn architecture() -> Result<Outcome> {
    let runtime = [
        "agent",
        "compaction",
        "context",
        "game",
        "inference",
        "mistralrs_backend",
        "settings",
        "store",
        "web",
        "mcp",
        "world",
    ];
    let violations = Archaven::new()
        .rule(forbid(
            "shared wire data stays independent of the server runtime",
            &["ui", "inspection"],
            &runtime,
            "the browser build must not depend on Store, Game or other runtime modules",
        ))
        .rule(forbid(
            "model, content and wire data stay independent of web and MCP",
            &["llm", "inspection", "scenario", "prompts", "tools"],
            &["web", "mcp"],
            "data shared by every feature must not depend on a transport",
        ))
        .rule(forbid(
            "persistence stays independent of transports and game orchestration",
            &["store"],
            &["web", "mcp", "game"],
            "Store is the data owner; transports and Game depend on it",
        ))
        .rule(forbid(
            "game operations stay independent of transports",
            &["game"],
            &["web", "mcp"],
            "game operations are shared by every transport",
        ))
        .check("src")
        .context("scan src for module dependencies")?;
    let mut details = String::new();
    for v in violations.iter() {
        writeln!(
            details,
            "{} -> {} ({}) at {}:{:?}",
            v.source().segments().join("::"),
            v.target().segments().join("::"),
            v.rule_name(),
            v.location().file().display(),
            v.location().line()
        )?;
    }
    Ok(Outcome {
        summary: format!("{} forbidden module dependencies", violations.len()),
        details,
        passed: violations.is_empty(),
    })
}

fn duplication() -> Result<Outcome> {
    let mut args: Vec<String> = [
        "jscpd", "-l", "5", "-k", "50", "-x", "1000000", "-z", "10mb",
    ]
    .map(String::from)
    .to_vec();
    args.extend(SOURCE_ROOTS.map(String::from));
    args.extend(["--no-gitignore", "-p", "**/*.{rs,cjs,js,sh}"].map(String::from));
    let options = jscpd_rs::get_options_from_args(args).context("duplication options")?;
    let result = jscpd_rs::detect_clones_and_statistic(&options).context("duplication scan")?;

    // A file the scanner skipped would silently shrink the checked scope.
    let scanned: HashSet<String> = result
        .sources
        .iter()
        .map(|s| s.path.replace('\\', "/"))
        .collect();
    let unscanned: Vec<String> = maintained_sources()?
        .into_iter()
        .filter(|f| !scanned.contains(f))
        .collect();
    if !unscanned.is_empty() {
        bail!("maintained files not scanned for duplication: {unscanned:?}");
    }

    let total = &result.statistics.total;
    let mut details = String::new();
    // Only start lines are reported: the detector's end line of a fragment that
    // matches many others is taken from one of those matches, so it is wrong.
    for clone in &result.clones {
        let (a, b) = (&clone.duplication_a, &clone.duplication_b);
        writeln!(
            details,
            "{}:{} = {}:{} ({} tokens)",
            a.source_id, a.start.line, b.source_id, b.start.line, clone.tokens
        )?;
    }
    Ok(Outcome {
        summary: format!(
            "{} files, {} lines, {} duplicated ({:.2}%, limit {MAX_DUPLICATED_LINE_PERCENT}%), {} clones",
            total.sources, total.lines, total.duplicated_lines, total.percentage, total.clones
        ),
        details,
        passed: total.percentage <= MAX_DUPLICATED_LINE_PERCENT,
    })
}

/// A function over the complexity limit, with its start line to tell
/// production code from test code.
struct Finding {
    location: String,
    start_line: usize,
    what: String,
}

fn complex_functions(space: &FuncSpace, file: &str, out: &mut Vec<Finding>) {
    if space.kind == SpaceKind::Function {
        let cyclomatic = space.metrics.cyclomatic.cyclomatic();
        let cognitive = space.metrics.cognitive.cognitive();
        if cyclomatic > MAX_COMPLEXITY || cognitive > MAX_COMPLEXITY {
            out.push(Finding {
                location: format!("{file}:{}-{}", space.start_line, space.end_line),
                start_line: space.start_line,
                what: format!(
                    "{}: cyclomatic {cyclomatic}, cognitive {cognitive}",
                    space.name.as_deref().unwrap_or("<unnamed>")
                ),
            });
        }
    }
    for child in &space.spaces {
        complex_functions(child, file, out);
    }
}

/// Over-limit functions of one file. An unsupported or unparsable file is an
/// error rather than a silent gap in coverage.
fn file_complexity(file: &str, exclude_tests: bool) -> Result<Vec<Finding>> {
    let extension = file.rsplit('.').next().context("file extension")?;
    let Some(lang) = get_from_ext(extension) else {
        bail!("no parser for {file}")
    };
    let code = fs::read(file).with_context(|| format!("read {file}"))?;
    let options = MetricsOptions::default().with_exclude_tests(exclude_tests);
    let space = analyze(Source::new(lang, &code), options)
        .map_err(|e| anyhow::anyhow!("{file} does not parse: {e:?}"))?;
    let mut found = Vec::new();
    complex_functions(&space, file, &mut found);
    Ok(found)
}

fn complexity() -> Result<Outcome> {
    let (mut production, mut tests) = (Vec::new(), Vec::new());
    for file in maintained_sources()? {
        let in_production: Vec<Finding> = file_complexity(&file, true)?;
        let production_lines: HashSet<usize> = in_production.iter().map(|f| f.start_line).collect();
        tests.extend(
            file_complexity(&file, false)?
                .into_iter()
                .filter(|f| !production_lines.contains(&f.start_line)),
        );
        production.extend(in_production);
    }
    let mut details = String::new();
    for (heading, findings) in [("production", &production), ("tests", &tests)] {
        writeln!(
            details,
            "## {heading}: {} functions over {MAX_COMPLEXITY}",
            findings.len()
        )?;
        for f in findings {
            writeln!(details, "{} {}", f.location, f.what)?;
        }
    }
    Ok(Outcome {
        summary: format!(
            "{} production and {} test functions over {MAX_COMPLEXITY}",
            production.len(),
            tests.len()
        ),
        details,
        passed: production.is_empty() && tests.is_empty(),
    })
}
