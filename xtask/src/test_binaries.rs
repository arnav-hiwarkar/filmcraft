//! `cargo xtask test-binaries`: the shared entry point for integration tests is `tests/it/main.rs`
//! with the test files as its modules (AGENTS.md, docs/testing.md). Each other test target, a
//! `tests/<name>.rs` file, a `tests/<dir>/main.rs` or a `[[test]]` entry, adds a separate link of the
//! crate and its dependencies on every CI runner.

use serde_json::Value;
use std::path::Path;

// Each exception matches the package, target name and package-relative source path.
type Exception = (&'static str, &'static str, &'static str);

const EXCEPTIONS: &[Exception] = &[
    // Keep these in separate processes for their process-wide state.
    ("filmcraft-codecs", "mpeg_opengop_seek", "tests/mpeg_opengop_seek.rs"),
    ("filmcraft-codecs", "pool_bitexact", "tests/pool_bitexact.rs"),
    ("filmcraft-engine", "background_job_threads", "tests/background_job_threads.rs"),
    ("filmcraft-engine", "data_dir_override", "tests/data_dir_override.rs"),
    ("filmcraft-engine", "queued_media_jobs", "tests/queued_media_jobs.rs"),
    ("filmcraft-frame", "pool_trim", "tests/pool_trim.rs"),
    ("filmcraft-frame", "pool_trim_planes", "tests/pool_trim_planes.rs"),
    ("filmcraft-platform", "hevc_probe", "tests/hevc_probe.rs"),
    ("filmcraft-platform", "media_stack", "tests/media_stack.rs"),
    ("filmcraft-platform", "nvenc_hevc_warm", "tests/nvenc_hevc_warm.rs"),
    ("filmcraft-platform", "setting", "tests/setting.rs"),
    ("filmcraft-platform", "vaapi_displays", "tests/vaapi_displays.rs"),
    ("filmcraft-text", "picker_families", "tests/picker_families.rs"),
    // Timed and hardware tests have nextest rules keyed to their existing names.
    ("filmcraft-render", "mixer_perf", "tests/mixer_perf.rs"),
    ("filmcraft-ui-egui", "play_ahead", "tests/play_ahead.rs"),
    ("filmcraft-platform", "nvenc_av1", "tests/nvenc_av1.rs"),
    ("filmcraft-platform", "nvenc_hevc_hdr_export", "tests/nvenc_hevc_hdr_export.rs"),
    // Standalone golden-image suite in a test-only package.
    ("filmcraft-golden", "golden", "tests/golden.rs"),
    // Remaining targets already present at the introduction of this check.
    ("filmcraft-audio-dsp", "loudness_oracle", "tests/loudness_oracle.rs"),
    ("filmcraft-cfb", "writer_scale", "tests/writer_scale.rs"),
    ("filmcraft-codecs", "cinemadng_mxf", "tests/cinemadng_mxf.rs"),
    ("filmcraft-codecs", "empty_edit_offset", "tests/empty_edit_offset.rs"),
    ("filmcraft-engine", "marker_properties", "tests/marker_properties.rs"),
    ("filmcraft-format", "fixtures", "tests/fixtures.rs"),
    ("filmcraft-gpu", "export_pipeline", "tests/export_pipeline.rs"),
    ("filmcraft-matroska", "oracle", "tests/oracle.rs"),
    ("filmcraft-media", "still_orientation", "tests/still_orientation.rs"),
    ("filmcraft-platform", "amf_export", "tests/amf_export.rs"),
    ("filmcraft-platform", "amf_probe", "tests/amf_probe.rs"),
    ("filmcraft-platform", "nvdec", "tests/nvdec.rs"),
    ("filmcraft-platform", "vaapi", "tests/vaapi.rs"),
    ("filmcraft-text", "underline_shift", "tests/underline_shift.rs"),
    ("filmcraft-ui-egui", "effect_color_hex_ui", "tests/effect_color_hex_ui.rs"),
    ("filmcraft-ui-egui", "flatpak_updates", "tests/flatpak_updates.rs"),
    ("filmcraft-ui-egui", "robustness_ui", "tests/robustness_ui.rs"),
];

/// A test target of a workspace package: its package, its name and its source path relative to
/// the package directory, with `/` separators.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    package: String,
    name: String,
    path: String,
}

/// The error lines for targets that are neither the `it` binary nor a listed exception.
fn violations(targets: &[Target], exceptions: &[Exception]) -> Vec<String> {
    targets
        .iter()
        .filter(|t| !(t.name == "it" && t.path == "tests/it/main.rs"))
        .filter(|t| !exceptions.iter().any(|&(package, name, path)| package == t.package && name == t.name && path == t.path))
        .map(|t| {
            format!(
                "{}: test target `{}` ({}) is a separate test binary; move it into `tests/it/` and declare it as a module in `tests/it/main.rs`",
                t.package, t.name, t.path
            )
        })
        .collect()
}

/// The test targets of every workspace package, from `cargo metadata --no-deps`.
fn targets(md: &Value) -> Vec<Target> {
    let mut v = Vec::new();
    for p in md["packages"].as_array().into_iter().flatten() {
        let package = p["name"].as_str().unwrap_or_default();
        let manifest = Path::new(p["manifest_path"].as_str().unwrap_or_default());
        let dir = manifest.parent().unwrap_or(Path::new(""));
        for t in p["targets"].as_array().into_iter().flatten() {
            if !t["kind"].as_array().is_some_and(|k| k.iter().any(|k| k == "test")) {
                continue;
            }
            let src = Path::new(t["src_path"].as_str().unwrap_or_default());
            let rel = src.strip_prefix(dir).unwrap_or(src);
            let path = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
            v.push(Target { package: package.into(), name: t["name"].as_str().unwrap_or_default().into(), path });
        }
    }
    v
}

pub fn run() -> Result<(), String> {
    let md = crate::metadata()?;
    let all = targets(&md);
    let errors = violations(&all, EXCEPTIONS);
    if errors.is_empty() {
        println!("test-binaries: ok ({} integration-test binaries checked)", all.len());
        Ok(())
    } else {
        Err(format!("test-binaries: new tests must use the shared `tests/it/main.rs` binary (AGENTS.md):\n{}", errors.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(package: &str, name: &str, path: &str) -> Target {
        Target { package: package.into(), name: name.into(), path: path.into() }
    }

    #[test]
    fn only_the_it_binary_or_a_listed_exception_passes() {
        let targets = [
            t("a", "it", "tests/it/main.rs"),
            t("a", "args", "tests/args.rs"),
            t("b", "qa", "tests/qa/main.rs"),
            t("c", "it", "tests/other.rs"),
            t("d", "probe", "tests/probe.rs"),
            t("d", "probe", "tests/probe/main.rs"),
            t("e", "probe", "tests/probe.rs"),
        ];
        let errors = violations(&targets, &[("d", "probe", "tests/probe.rs")]);
        assert_eq!(errors.len(), 5, "{errors:#?}");
        let rejected = [
            "a: test target `args` (tests/args.rs)",
            "b: test target `qa` (tests/qa/main.rs)",
            "c: test target `it` (tests/other.rs)",
            "d: test target `probe` (tests/probe/main.rs)",
            "e: test target `probe` (tests/probe.rs)",
        ];
        for (error, target) in errors.iter().zip(rejected) {
            assert!(error.starts_with(target), "{error}");
        }
    }

    #[test]
    fn targets_are_read_relative_to_their_package() {
        let md = serde_json::json!({"packages": [{
            "name": "filmcraft-time",
            "manifest_path": "/w/crates/time/Cargo.toml",
            "targets": [
                {"name": "filmcraft_time", "kind": ["lib"], "src_path": "/w/crates/time/src/lib.rs"},
                {"name": "it", "kind": ["test"], "src_path": "/w/crates/time/tests/it/main.rs"},
                {"name": "probe", "kind": ["test"], "src_path": "/w/crates/time/tests/probe.rs"}
            ]
        }]});
        assert_eq!(targets(&md), [t("filmcraft-time", "it", "tests/it/main.rs"), t("filmcraft-time", "probe", "tests/probe.rs")]);
    }
}
