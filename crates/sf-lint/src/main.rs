//! Repository anti-pattern linter.

mod config;
mod no_comments;
mod rules;

use std::path::PathBuf;
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::rules::{Rule, SourceFile};

struct Args {
    rule: Option<String>,
    list: bool,
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        rule: None,
        list: false,
    };
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--list" => args.list = true,
            "--rule" => {
                let value = iter.next().context("--rule requires a rule id")?;
                args.rule = Some(value);
            }
            other if other.starts_with("--rule=") => {
                args.rule = Some(other["--rule=".len()..].to_string());
            }
            other => bail!("unknown argument {other}"),
        }
    }
    if args.list && args.rule.is_some() {
        bail!("--list and --rule cannot be used together");
    }
    Ok(args)
}

fn repo_root() -> Result<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("failed to run git rev-parse")?;
    if !output.status.success() {
        bail!("not inside a git repository");
    }
    let path = String::from_utf8(output.stdout).context("repository root is not valid utf-8")?;
    Ok(PathBuf::from(path.trim()))
}

fn tracked_files(root: &PathBuf) -> Result<Vec<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .context("failed to run git ls-files")?;
    if !output.status.success() {
        bail!("git ls-files failed");
    }
    let mut files = Vec::new();
    for part in output.stdout.split(|byte| *byte == 0) {
        if part.is_empty() {
            continue;
        }
        files.push(String::from_utf8(part.to_vec()).context("tracked path is not valid utf-8")?);
    }
    files.sort();
    Ok(files)
}

fn run() -> Result<ExitCode> {
    let args = parse_args()?;
    let rules = rules::all();
    if args.list {
        for rule in &rules {
            println!("{}: {}", rule.id(), rule.description());
        }
        return Ok(ExitCode::SUCCESS);
    }
    let selected: Vec<&Box<dyn Rule>> = match &args.rule {
        Some(id) => {
            let matched: Vec<&Box<dyn Rule>> =
                rules.iter().filter(|rule| rule.id() == id).collect();
            if matched.is_empty() {
                bail!("unknown rule {id}");
            }
            matched
        }
        None => rules.iter().collect(),
    };
    let root = repo_root()?;
    let config = Config::load(&root)?;
    let files = tracked_files(&root)?;
    let mut results = Vec::new();
    for path in &files {
        let full = root.join(path);
        let bytes =
            std::fs::read(&full).with_context(|| format!("failed to read {}", full.display()))?;
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let source = SourceFile { path, text: &text };
        for rule in &selected {
            let findings = rule.check(&source, &config);
            for finding in findings {
                results.push((
                    path.clone(),
                    finding.line,
                    finding.col,
                    rule.id(),
                    finding.message,
                ));
            }
        }
    }
    results.sort();
    let count = results.len();
    for (path, line, col, rule_id, message) in results {
        println!("{path}:{line}:{col}: {rule_id}: {message}");
    }
    if count == 0 {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(1))
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("sf-lint: {error:#}");
            ExitCode::from(2)
        }
    }
}
