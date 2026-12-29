//! Build the pinned compiler gate without modifying a Cargo manifest or lockfile.
//!
//! Replaces `tools/compiler-lints/bootstrap.py`.
//!
//! Build and run with stdlib-only `rustc`:
//!   mkdir -p tools/compiler-lints/bin &&
//!   rustc --edition=2024 -Dwarnings -Copt-level=2 tools/compiler-lints/bootstrap.rs -o tools/compiler-lints/bin/fogscrib-bootstrap &&
//!   tools/compiler-lints/bin/fogscrib-bootstrap [--check] [--lint] [--results-dir <dir>]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn json_escape(input: &str) -> String {
    let mut out = String::new();
    out.push('"');
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn find_repo_root() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = env::current_dir() {
        candidates.push(cwd);
    }
    if let Ok(exe) = env::current_exe()
        && let Ok(canon) = exe.canonicalize()
        && let Some(parent) = canon.parent()
    {
        candidates.push(parent.to_path_buf());
    }
    for start in candidates {
        for ancestor in start.ancestors() {
            if ancestor.join("tools/compiler-lints/driver.rs").is_file()
                && ancestor.join("rust-toolchain.toml").is_file()
            {
                return Ok(ancestor.to_path_buf());
            }
        }
    }
    Err(
        "could not locate repository root containing tools/compiler-lints/driver.rs and rust-toolchain.toml"
            .into(),
    )
}

fn parse_toolchain_channel(toml_text: &str) -> Result<String, String> {
    let mut in_toolchain = false;
    for raw_line in toml_text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_toolchain = line == "[toolchain]";
            continue;
        }
        if in_toolchain
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "channel"
        {
            let trimmed = value.trim();
            if let Some(unquoted) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                return Ok(unquoted.to_owned());
            }
        }
    }
    Err("rust-toolchain.toml missing [toolchain] channel".into())
}

fn run_cmd(
    program: &str,
    args: &[String],
    name: &str,
    root: &Path,
    results: &Path,
    env_map: &BTreeMap<String, String>,
) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(root).env_clear().envs(env_map);
    let output = cmd
        .output()
        .map_err(|err| format!("failed to spawn {program} for {name}: {err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let code = output
        .status
        .code()
        .map(|c| c.to_string())
        .unwrap_or_else(|| "signal".to_string());

    fs::write(results.join(format!("{name}.stdout.log")), &stdout)
        .map_err(|err| format!("write {name}.stdout.log: {err}"))?;
    fs::write(results.join(format!("{name}.stderr.log")), &stderr)
        .map_err(|err| format!("write {name}.stderr.log: {err}"))?;

    let mut full_cmd = Vec::with_capacity(args.len() + 1);
    full_cmd.push(json_escape(program));
    for arg in args {
        full_cmd.push(json_escape(arg));
    }
    let json = format!(
        "{{\n  \"command\": [\n    {}\n  ],\n  \"exit_code\": {code}\n}}\n",
        full_cmd.join(",\n    ")
    );
    fs::write(results.join(format!("{name}.json")), json)
        .map_err(|err| format!("write {name}.json: {err}"))?;

    if !output.status.success() {
        return Err(format!("{name} failed ({code}):\n{stderr}"));
    }
    Ok(stdout.trim().to_owned())
}

fn rs_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).map_err(|err| format!("read_dir {}: {err}", dir.display()))? {
        let entry = entry.map_err(|err| format!("read_dir entry: {err}"))?;
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn build_gate(
    temp_dir: &Path,
    here: &Path,
    root: &Path,
    results: &Path,
    env_map: &mut BTreeMap<String, String>,
    toolchain: &str,
    check_only: bool,
) -> Result<(), String> {
    let mut sources: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    for src in rs_files(here)? {
        let bytes = fs::read(&src).map_err(|err| format!("read {}: {err}", src.display()))?;
        sources.insert(src, bytes);
    }
    let toolchain_path = root.join("rust-toolchain.toml");
    sources.insert(
        toolchain_path.clone(),
        fs::read(&toolchain_path).map_err(|err| format!("read rust-toolchain.toml: {err}"))?,
    );

    let suffix = env::consts::EXE_SUFFIX;
    let mut driver_args = vec![
        format!("+{toolchain}"),
        "--edition=2024".into(),
        "-Dwarnings".into(),
        "-Copt-level=2".into(),
        "--crate-name=fogscrib_lint_driver".into(),
        here.join("driver.rs").to_string_lossy().into_owned(),
    ];
    if check_only {
        driver_args.push("--emit=metadata".into());
        driver_args.push("--out-dir".into());
        driver_args.push(temp_dir.to_string_lossy().into_owned());
    } else {
        let sysroot = env_map
            .get("FOGSCRIB_LINT_SYSROOT")
            .ok_or("FOGSCRIB_LINT_SYSROOT missing")?;
        driver_args.push("-Cprefer-dynamic".into());
        driver_args.push("-L".into());
        driver_args.push(format!(
            "native={}",
            Path::new(sysroot).join("lib").display()
        ));
        driver_args.push("-o".into());
        driver_args.push(
            temp_dir
                .join(format!("fogscrib-lint-driver{suffix}"))
                .to_string_lossy()
                .into_owned(),
        );
    }
    run_cmd(
        "rustc",
        &driver_args,
        "driver-build",
        root,
        results,
        env_map,
    )?;

    if !check_only {
        env_map.remove("RUSTC_BOOTSTRAP");
        let wrapper_args = vec![
            format!("+{toolchain}"),
            "--edition=2024".into(),
            "-Dwarnings".into(),
            "-Copt-level=2".into(),
            "--crate-name=fogscrib_rustc".into(),
            here.join("wrapper.rs").to_string_lossy().into_owned(),
            "-o".into(),
            temp_dir
                .join(format!("fogscrib-rustc{suffix}"))
                .to_string_lossy()
                .into_owned(),
        ];
        run_cmd(
            "rustc",
            &wrapper_args,
            "wrapper-build",
            root,
            results,
            env_map,
        )?;

        for (path, expected) in &sources {
            let current =
                fs::read(path).map_err(|err| format!("re-read {}: {err}", path.display()))?;
            if &current != expected {
                return Err("compiler policy changed during bootstrap; nothing installed".into());
            }
        }

        let bin_dir = here.join("bin");
        for name in [
            format!("fogscrib-lint-driver{suffix}"),
            format!("fogscrib-rustc{suffix}"),
        ] {
            let built = temp_dir.join(&name);
            let destination = bin_dir.join(&name);
            if cfg!(windows) && destination.exists() {
                let retired = bin_dir.join(format!("retired-{}", process::id()));
                let _ = fs::create_dir_all(&retired);
                let _ = fs::rename(&destination, retired.join(&name));
            }
            fs::rename(&built, &destination).map_err(|err| {
                format!(
                    "install {} -> {}: {err}",
                    built.display(),
                    destination.display()
                )
            })?;
        }
    }
    Ok(())
}

fn run_main() -> Result<(), String> {
    let mut check_only = false;
    let mut lint = false;
    let mut results_override: Option<PathBuf> = None;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" => check_only = true,
            "--lint" => lint = true,
            "--results-dir" => {
                let val = args
                    .next()
                    .ok_or("--results-dir requires a directory path")?;
                results_override = Some(PathBuf::from(val));
            }
            "--help" | "-h" => {
                println!("Usage: fogscrib-bootstrap [--check] [--lint] [--results-dir <dir>]");
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let root = find_repo_root()?;
    let here = root.join("tools/compiler-lints");
    let bin_dir = here.join("bin");
    let results = match results_override {
        Some(p) if p.is_absolute() => p,
        Some(p) => env::current_dir()
            .map_err(|err| format!("current_dir: {err}"))?
            .join(p),
        None => here.join("results"),
    };
    fs::create_dir_all(&bin_dir).map_err(|err| format!("create bin dir: {err}"))?;
    fs::create_dir_all(&results).map_err(|err| format!("create results dir: {err}"))?;

    let toolchain_toml = fs::read_to_string(root.join("rust-toolchain.toml"))
        .map_err(|err| format!("read rust-toolchain.toml: {err}"))?;
    let toolchain = parse_toolchain_channel(&toolchain_toml)?;

    let mut env_map: BTreeMap<String, String> = env::vars().collect();
    let sysroot = run_cmd(
        "rustc",
        &[format!("+{toolchain}"), "--print".into(), "sysroot".into()],
        "sysroot",
        &root,
        &results,
        &env_map,
    )?;
    let identity = run_cmd(
        "rustc",
        &[format!("+{toolchain}"), "-vV".into()],
        "identity",
        &root,
        &results,
        &env_map,
    )?;
    let host = identity
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .ok_or("rustc -vV output missing host line")?
        .to_owned();

    env_map.insert("FOGSCRIB_LINT_SYSROOT".into(), sysroot);
    env_map.insert("FOGSCRIB_LINT_HOST".into(), host);
    env_map.insert("FOGSCRIB_LINT_IDENTITY".into(), identity.clone());
    env_map.insert("RUSTC_BOOTSTRAP".into(), "fogscrib_lint_driver".into());

    let temp_dir = bin_dir.join(format!("build-{}", process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).map_err(|err| format!("create temp build dir: {err}"))?;
    let _guard = TempDirGuard(temp_dir.clone());
    build_gate(
        &temp_dir,
        &here,
        &root,
        &results,
        &mut env_map,
        &toolchain,
        check_only,
    )?;

    let suffix = env::consts::EXE_SUFFIX;
    if lint && !check_only {
        let gate_bin = bin_dir
            .join(format!("fogscrib-rustc{suffix}"))
            .to_string_lossy()
            .into_owned();
        for source in rs_files(&here)? {
            let stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            // policy is `mod policy` of driver.rs: the gate checks it as part
            // of the driver, never on its own.
            if stem == "policy" {
                continue;
            }
            env_map.insert("RUSTC_BOOTSTRAP".into(), "fogscrib_lint_driver".into());
            if stem == "gate_test" {
                run_cmd(
                    &gate_bin,
                    &[
                        "--edition=2024".into(),
                        "-Dwarnings".into(),
                        "--test".into(),
                        source.to_string_lossy().into_owned(),
                        "-o".into(),
                        bin_dir
                            .join(format!("gate_test{suffix}"))
                            .to_string_lossy()
                            .into_owned(),
                    ],
                    &format!("{stem}-self-lint"),
                    &root,
                    &results,
                    &env_map,
                )?;
                continue;
            }
            let crate_name = match stem {
                "driver" => "fogscrib_lint_driver",
                "wrapper" => "fogscrib_rustc",
                _ => "fogscrib_bootstrap",
            };
            run_cmd(
                &gate_bin,
                &[
                    "--edition=2024".into(),
                    "-Dwarnings".into(),
                    format!("--crate-name={crate_name}"),
                    "--emit=metadata".into(),
                    source.to_string_lossy().into_owned(),
                    "--out-dir".into(),
                    bin_dir.to_string_lossy().into_owned(),
                ],
                &format!("{stem}-self-lint"),
                &root,
                &results,
                &env_map,
            )?;
        }
    }

    let first_line = identity.lines().next().unwrap_or(&identity);
    println!(
        "Compiler gate built with {first_line}; full logs: {}",
        results.display()
    );
    Ok(())
}

fn main() {
    if let Err(err) = run_main() {
        eprintln!("{err}");
        process::exit(1);
    }
}
