//! `cargo xtask ci [--lint|--tests [--shard K/N]]`: the gate. Bare `ci` runs every step, `--lint`
//! every step except the tests (CI's lint leg; clippy still checks the test targets), `--tests` the
//! tests (CI's test legs). `--lint` and `--tests` pass `--locked` to Cargo, as CI did before.
//!
//! The test legs follow the shared gate's selection (craft-common-actions `gate.yml`): `GATE_TESTS`
//! is `all` (or unset), `none`, or `some` with the nextest filter `GATE_TEST_FILTER` and the
//! unaffected workspace members `GATE_TEST_SKIP`, whose doctests are left out. `CRAFT_CACHE_UNITS`
//! names the file the cache trim keeps the recorded build units of. With `RED_CHECK=true` the first
//! test leg then runs `red-check` against `HEAD^1`.

use std::process::Command;

use crate::{assets, layers, red_check, run, test_binaries, wasm};

/// Which gate steps run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    All,
    Lint,
    Tests,
}

impl Part {
    pub fn from_args(args: &[String]) -> Result<Part, String> {
        match (args.iter().any(|a| a == "--lint"), args.iter().any(|a| a == "--tests")) {
            (true, true) => Err("ci: pass --lint or --tests, not both".into()),
            (true, false) => Ok(Part::Lint),
            (false, true) => Ok(Part::Tests),
            (false, false) => Ok(Part::All),
        }
    }

    fn runs(self, leg: Leg) -> bool {
        match self {
            Part::All => true,
            Part::Lint => leg == Leg::Lint,
            Part::Tests => leg == Leg::Tests,
        }
    }
}

/// The CI leg a gate step belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Leg {
    Lint,
    Tests,
}

/// `--shard K/N` (or `--shard=K/N`): leg K of N that together run one gate's tests. Nextest splits
/// its tests over the legs by name hash, `hash:K/N`; leg 1 also runs the rest (the translation
/// report, the doctests and red-check) and records their build units for the cache. With N=1 the
/// one leg runs everything, as an unsharded gate does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shard {
    /// 1..=n
    pub k: u32,
    pub n: u32,
}

/// A number in `--shard`: decimal digits only, so `+2` and `-1` are refused.
fn shard_number(t: &str) -> Option<u32> {
    if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) { t.parse().ok() } else { None }
}

impl Shard {
    pub fn parse(s: &str) -> Result<Shard, String> {
        let bad = || format!("--shard takes K/N with 1 <= K <= N, got `{s}`");
        let (k, n) = s.split_once('/').ok_or_else(bad)?;
        let (k, n) = (shard_number(k).ok_or_else(bad)?, shard_number(n).ok_or_else(bad)?);
        if k == 0 || k > n {
            return Err(bad());
        }
        Ok(Shard { k, n })
    }

    /// The `--shard K/N` or `--shard=K/N` in `args`. A second one, or a `--shard` with no value, is an error.
    pub fn from_args(args: &[String]) -> Result<Option<Shard>, String> {
        let mut found = None;
        for (i, arg) in args.iter().enumerate() {
            let value = if arg == "--shard" {
                args.get(i + 1).map(String::as_str).ok_or("--shard needs K/N")?
            } else if let Some(value) = arg.strip_prefix("--shard=") {
                value
            } else {
                continue;
            };
            if found.replace(Shard::parse(value)?).is_some() {
                return Err("--shard given twice: pass one K/N".into());
            }
        }
        Ok(found)
    }

    fn partition(self) -> String {
        format!("hash:{}/{}", self.k, self.n)
    }
}

/// The workspace tests a leg runs, as the shared gate selected them.
#[derive(Clone, Debug, PartialEq)]
enum Selection {
    All,
    Nothing,
    /// A nextest filter and the unaffected members whose doctests are left out.
    Affected {
        filter: String,
        skip: Vec<String>,
    },
}

impl Selection {
    fn from_env(var: impl Fn(&str) -> Option<String>) -> Result<Selection, String> {
        let set = |k: &str| var(k).filter(|v| !v.is_empty());
        match set("GATE_TESTS").as_deref().unwrap_or("all") {
            "all" => Ok(Selection::All),
            "none" => Ok(Selection::Nothing),
            "some" => {
                let filter = set("GATE_TEST_FILTER").ok_or("GATE_TESTS=some: missing the affected nextest filter GATE_TEST_FILTER")?;
                let skip = set("GATE_TEST_SKIP").ok_or("GATE_TESTS=some: missing the unaffected workspace members GATE_TEST_SKIP")?;
                Ok(Selection::Affected { filter, skip: skip.split_whitespace().map(str::to_string).collect() })
            }
            other => Err(format!("unknown test selection GATE_TESTS={other}")),
        }
    }

    fn includes(&self, member: &str) -> bool {
        match self {
            Selection::All => true,
            Selection::Nothing => false,
            Selection::Affected { skip, .. } => !skip.iter().any(|m| m == member),
        }
    }
}

/// Cargo's JSON messages with diagnostics rendered for people on stderr, the format the cache trim reads.
const JSON_MESSAGES: &str = "json-render-diagnostics";

/// The test whose output lists the interface strings each catalog lacks.
const I18N_REPORT: [&str; 4] = ["--", "--exact", "i18n::tests::missing_translations_report", "--nocapture"];

/// One leg's tests.
struct TestPlan {
    nextest: bool,
    locked: bool,
    selection: Selection,
    shard: Option<Shard>,
}

impl TestPlan {
    /// `--workspace`, `--locked` on CI legs, then `extra`, for the commands that build the tests.
    fn selection_args(&self, extra: &[&str]) -> Vec<String> {
        let locked = self.locked.then_some("--locked");
        std::iter::once("--workspace").chain(locked).chain(extra.iter().copied()).map(str::to_string).collect()
    }

    /// Lib, bin and integration tests (examples aren't linked; clippy checked them).
    fn test_command(&self, record: bool) -> Command {
        let mut c = Command::new(env!("CARGO"));
        if self.nextest {
            c.args(["nextest", "run"]);
            if record {
                c.args(["--cargo-message-format", JSON_MESSAGES]);
            }
        } else {
            c.arg("test");
            if record {
                c.args(["--message-format", JSON_MESSAGES]);
            }
        }
        c.args(self.selection_args(&["--lib", "--bins", "--tests", "--no-fail-fast"]));
        if let Selection::Affected { filter, .. } = &self.selection {
            c.args(["-E", filter]);
        }
        if let Some(s) = self.shard {
            c.args(["--partition", &s.partition()]);
        }
        // A few members' tests, or a share of them, can be empty.
        if matches!(self.selection, Selection::Affected { .. }) {
            c.arg("--no-tests=pass");
        }
        c
    }

    /// Doctests, which nextest doesn't run, without the unaffected members'.
    fn doctest_command(&self, record: bool) -> Command {
        let mut c = Command::new(env!("CARGO"));
        c.arg("test");
        if record {
            c.args(["--message-format", JSON_MESSAGES]);
        }
        c.args(self.selection_args(&["--doc"]));
        if let Selection::Affected { skip, .. } = &self.selection {
            for member in skip {
                c.args(["--exclude", member]);
            }
        }
        c
    }

    /// The missing-translations report (`i18n::tests::missing_translations_report` in
    /// `filmcraft-ui-egui`), printed to the log. The same packages and targets as the tests, so it
    /// reuses their build: `-p filmcraft-ui-egui --lib` alone resolves features differently.
    fn i18n_command(&self, record: bool) -> Command {
        let mut c = Command::new(env!("CARGO"));
        c.arg("test");
        if record {
            c.args(["--message-format", JSON_MESSAGES]);
        }
        c.args(self.selection_args(&["--lib", "--bins", "--tests"])).args(I18N_REPORT);
        c
    }

    /// Whether this leg runs the tests outside nextest's share: the translation report, the
    /// doctests and red-check. Leg 1 saves the workspace cache, so it records their units.
    fn runs_rest(&self) -> bool {
        self.shard.is_none_or(|s| s.k == 1)
    }

    fn check(&self) -> Result<(), String> {
        if self.nextest {
            return Ok(());
        }
        if self.shard.is_some() {
            return Err("--shard needs cargo-nextest: cargo test cannot split the tests (install: cargo install cargo-nextest --locked)".into());
        }
        if matches!(self.selection, Selection::Affected { .. }) {
            return Err("GATE_TESTS=some needs cargo-nextest for its filter (install: cargo install cargo-nextest --locked)".into());
        }
        Ok(())
    }

    /// The tests, then on leg 1 the translation report, the doctests when the tests passed, and
    /// red-check. The translation report never fails the gate.
    fn run(&self) -> Result<(), String> {
        self.check()?;
        if !self.nextest {
            println!("cargo-nextest not found, running cargo test (install: cargo install cargo-nextest --locked)");
        }
        let record = unit_record();
        if let Some(r) = &record {
            // `cargo xtask` built this binary; record its units too, or the trim drops them.
            let mut c = Command::new(env!("CARGO"));
            c.args(["build", "--quiet", "--package", "xtask", "--bins", "--message-format", JSON_MESSAGES]);
            if let Err(e) = run_recording(&mut c, r) {
                eprintln!("ci: xtask's build units are not recorded: {e}");
            }
        }
        let record = record.as_deref();
        let mut failed = vec![];
        if self.selection == Selection::Nothing {
            println!("No workspace tests are affected.");
        } else {
            let tested = run_recorded(&mut self.test_command(record.is_some()), record);
            if self.runs_rest() {
                if self.selection.includes("filmcraft-ui-egui")
                    && let Err(e) = run_recorded(&mut self.i18n_command(record.is_some()), record)
                {
                    warn("The translation report could not be printed", &e);
                }
                if tested.is_ok()
                    && let Err(e) = run_recorded(&mut self.doctest_command(record.is_some()), record)
                {
                    failed.push(e);
                }
            }
            if let Err(e) = tested {
                failed.insert(0, e);
            }
        }
        // Last: its base tree builds in this target directory.
        if self.runs_rest()
            && let Some(Err(e)) = red_check::gate()
        {
            failed.push(e);
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    }
}

fn warn(title: &str, why: &str) {
    if std::env::var_os("GITHUB_ACTIONS").is_some() {
        println!("::warning title={title}::{}", why.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A"));
    } else {
        eprintln!("warning: {title}: {why}");
    }
}

/// With `RED_CHECK=true`, the leg that runs the rest checks the change against its first parent:
/// on a pull request's merge commit, the base branch.
fn arm_red_check(plan: &TestPlan) {
    if !std::env::var("RED_CHECK").is_ok_and(|v| matches!(v.trim(), "true" | "1")) {
        return;
    }
    if !plan.runs_rest() {
        println!("ci: red-check runs on the first test leg, not this one");
        return;
    }
    let out = Command::new("git").args(["rev-parse", "--verify", "--quiet", "HEAD^1^{commit}"]).output();
    match out {
        Ok(o) if o.status.success() => {
            let sha = String::from_utf8_lossy(&o.stdout).trim().to_string();
            println!("ci: red-check against HEAD^1 ({sha}) after the tests");
            red_check::set_gate_base(&sha);
        }
        Ok(_) => warn("Red check could not run", "HEAD^1 is not in the checkout: fetch the base commit"),
        Err(e) => warn("Red check could not run", &format!("git: {e}")),
    }
}

/// Variables that turn a test's skip into a failure, set on CI for the commands xtask runs through
/// `run` and `run_recording`. GitHub Actions and most CI services set `CI`. A variable the job sets
/// itself is left alone.
const CI_REQUIRED_ENV: &[(&str, &str)] = &[("FILMCRAFT_REQUIRE_GPU", "1")];

/// The `CI_REQUIRED_ENV` entries to add, given a lookup of xtask's own environment.
pub fn ci_required_env(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Vec<(&'static str, &'static str)> {
    let on_ci = var("CI").is_some_and(|v| !v.is_empty() && v != "false" && v != "0");
    if !on_ci {
        return vec![];
    }
    CI_REQUIRED_ENV.iter().copied().filter(|(k, _)| var(k).is_none()).collect()
}

/// The file the cache action names in `CRAFT_CACHE_UNITS` on a leg that saves the cache: the trim
/// keeps only the build units recorded in it (Cargo's `{"reason":…}` lines).
fn unit_record() -> Option<std::path::PathBuf> {
    std::env::var_os("CRAFT_CACHE_UNITS").filter(|v| !v.is_empty()).map(std::path::PathBuf::from)
}

/// `run`, appending the command's Cargo JSON messages to `record` when there is one.
fn run_recorded(cmd: &mut Command, record: Option<&std::path::Path>) -> Result<(), String> {
    match record {
        Some(r) => run_recording(cmd, r),
        None => run(cmd),
    }
}

/// Runs `cmd`, appending the stdout lines that are Cargo messages to `record` and passing the
/// others (test output) through.
fn run_recording(cmd: &mut Command, record: &std::path::Path) -> Result<(), String> {
    use std::io::{BufRead, Write};
    cmd.envs(ci_required_env(|k| std::env::var_os(k)));
    eprintln!("$ {cmd:?}");
    let mut file = match std::fs::OpenOptions::new().create(true).append(true).open(record) {
        Ok(f) => Some(f),
        Err(e) => {
            eprintln!("ci: opening {} failed, its units are not recorded: {e}", record.display());
            None
        }
    };
    let mut child = cmd.stdout(std::process::Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    let mut unrecorded = None;
    if let Some(out) = child.stdout.take() {
        let mut stdout = std::io::stdout().lock();
        for line in std::io::BufReader::new(out).split(b'\n').map_while(Result::ok) {
            let r = if line.starts_with(br#"{"reason":"#) {
                file.as_mut().map_or(Ok(()), |f| f.write_all(&line).and_then(|()| f.write_all(b"\n")))
            } else {
                stdout.write_all(&line).and_then(|()| stdout.write_all(b"\n"))
            };
            if let Err(e) = r {
                unrecorded.get_or_insert(e);
            }
        }
    }
    let st = child.wait().map_err(|e| e.to_string())?;
    if let Some(e) = unrecorded {
        eprintln!("ci: writing {} or stdout failed: {e}", record.display());
    }
    if st.success() { Ok(()) } else { Err(format!("failed: {cmd:?}")) }
}

fn has_nextest() -> bool {
    Command::new(env!("CARGO")).args(["nextest", "--version"]).output().is_ok_and(|o| o.status.success())
}

/// `cargo xtask ci` with its arguments. Steps run in order and stop at the first failure.
pub fn main(args: &[String]) -> Result<(), String> {
    let part = Part::from_args(args)?;
    let shard = Shard::from_args(args)?;
    if shard.is_some() && part != Part::Tests {
        return Err("ci: --shard splits the tests, so it needs --tests".into());
    }
    for (k, v) in ci_required_env(|k| std::env::var_os(k)) {
        println!("ci: CI is set, so {k}={v}: the GPU tests fail instead of skipping without a GPU");
    }
    let locked = part != Part::All;
    let cargo = |a: &[&str]| {
        let mut c = Command::new(env!("CARGO"));
        c.args(a);
        c
    };
    // --keep-going: one run reports every crate's warnings, not only the first failing crate's.
    let clippy: &[&str] = if locked {
        &["clippy", "--workspace", "--all-targets", "--locked", "--keep-going", "--", "-D", "warnings"]
    } else {
        &["clippy", "--workspace", "--all-targets", "--keep-going", "--", "-D", "warnings"]
    };
    let tests = || {
        let selection = Selection::from_env(|k| std::env::var(k).ok())?;
        let plan = TestPlan { nextest: has_nextest(), locked, selection, shard };
        arm_red_check(&plan);
        plan.run()
    };
    let stages: [(Leg, &dyn Fn() -> Result<(), String>); 7] = [
        (Leg::Lint, &|| run(&mut cargo(&["fmt", "--check"]))),
        (Leg::Lint, &|| run(&mut cargo(clippy))),
        (Leg::Tests, &tests),
        (Leg::Lint, &layers),
        (Leg::Lint, &assets),
        (Leg::Lint, &test_binaries::run),
        (Leg::Lint, &wasm),
    ];
    for (leg, stage) in stages {
        if part.runs(leg) {
            stage()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    fn shown(c: &Command) -> String {
        c.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn shard_takes_one_k_of_n() {
        assert_eq!(Shard::from_args(&args("--tests --shard 2/4")), Ok(Some(Shard { k: 2, n: 4 })));
        assert_eq!(Shard::from_args(&args("--shard=1/1")), Ok(Some(Shard { k: 1, n: 1 })));
        assert_eq!(Shard::from_args(&args("--tests")), Ok(None));
        for bad in ["--shard", "--shard 0/4", "--shard 5/4", "--shard 1/0", "--shard +1/2", "--shard 1/-2", "--shard 1", "--shard 1/2 --shard=2/2"] {
            assert!(Shard::from_args(&args(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn every_test_runs_on_one_leg() {
        for n in 1..=4 {
            let plans: Vec<TestPlan> =
                (1..=n).map(|k| TestPlan { nextest: true, locked: true, selection: Selection::All, shard: Some(Shard { k, n }) }).collect();
            let partitions: Vec<String> = plans.iter().map(|p| shown(&p.test_command(false))).collect();
            for k in 1..=n {
                assert!(partitions[k as usize - 1].ends_with(&format!("--partition hash:{k}/{n}")), "{partitions:?}");
            }
            assert_eq!(plans.iter().filter(|p| p.runs_rest()).count(), 1);
        }
    }

    #[test]
    fn some_selection_filters_tests_and_skips_unaffected_doctests() {
        let env = |vars: &'static [(&'static str, &'static str)]| move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string());
        assert_eq!(Selection::from_env(env(&[])), Ok(Selection::All));
        assert_eq!(Selection::from_env(env(&[("GATE_TESTS", "none")])), Ok(Selection::Nothing));
        assert!(Selection::from_env(env(&[("GATE_TESTS", "some"), ("GATE_TEST_FILTER", "package(=a)")])).is_err());
        assert!(Selection::from_env(env(&[("GATE_TESTS", "most")])).is_err());
        let selection =
            Selection::from_env(env(&[("GATE_TESTS", "some"), ("GATE_TEST_FILTER", "package(=a)"), ("GATE_TEST_SKIP", "b filmcraft-ui-egui")])).unwrap();
        assert!(!selection.includes("filmcraft-ui-egui"));
        let plan = TestPlan { nextest: true, locked: true, selection, shard: None };
        let tests = shown(&plan.test_command(false));
        assert!(tests.contains("-E package(=a)") && tests.contains("--no-tests=pass"), "{tests}");
        let doc = shown(&plan.doctest_command(false));
        assert!(doc.contains("--exclude b") && doc.contains("--exclude filmcraft-ui-egui"), "{doc}");
        // a filter or a shard needs nextest; cargo test would run everything on every leg
        assert!(TestPlan { nextest: false, ..plan }.check().is_err());
    }

    #[test]
    fn ci_requires_a_gpu_unless_the_job_says_otherwise() {
        use std::ffi::OsString;
        let env = |vars: &'static [(&'static str, &'static str)]| move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| OsString::from(v));
        assert_eq!(ci_required_env(env(&[("CI", "true")])), [("FILMCRAFT_REQUIRE_GPU", "1")]);
        let off: [&'static [(&'static str, &'static str)]; 5] =
            [&[], &[("CI", "")], &[("CI", "false")], &[("CI", "0")], &[("CI", "true"), ("FILMCRAFT_REQUIRE_GPU", "1")]];
        for off in off {
            assert!(ci_required_env(env(off)).is_empty(), "{off:?}");
        }
    }
}
