/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The release workflows, read and run without a runner: the steps that decide what a release
//! is called and what it carries are lifted out of their YAML and run by `sh` and `bash`, and the
//! job gates are evaluated over the branch, tag, caller and input contexts a run can have.
//!
//! One version string has to satisfy pip, dpkg, rpm and apk at once. The tag a maintainer types
//! into the Release workflow becomes the wheel version, the image tags and the version stamped
//! into every native package, so it has to be a PEP 440 version, a pre-release such as 2.0.0rc0
//! included, spelled the way pip normalizes it. Each packager then has to be handed the spelling
//! it orders correctly: dpkg and rpm read 2.0.0rc0 as newer than 2.0.0 and need the tilde form,
//! apk cannot parse it at all. Get any of those wrong and the release either never starts or
//! ships an rc that outranks the release superseding it.
//!
//! What a release carries is the files of the artifacts it downloads by name, each of a kind it
//! lists: the download steps are matched against the names of the artifacts a run leaves, the
//! collect step runs over a tree holding one file of each kind, and what a user would see on the
//! release page is read back with the SHA-256 sums it is listed under. A file of no kind, or a
//! kind with no file, stops the release.
//!
//! These need only `sh` and `bash`, so they run with `cargo test --workspace`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use selkies_suites::{Checks, on_path, repo, workdir};

fn workflow(name: &str) -> String {
    std::fs::read_to_string(repo().join(".github/workflows").join(name))
        .unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// The script of the `run: |` block after the line `marker` of `source`, lifted out of the YAML.
fn step_script(source: &str, marker: &str) -> Option<String> {
    let lines: Vec<&str> = source.lines().collect();
    let start = lines.iter().position(|ln| ln.trim() == marker)?;
    let run = (start..lines.len()).find(|&i| lines[i].trim() == "run: |")?;
    let first = lines.get(run + 1)?;
    let indent = first.len() - first.trim_start().len();
    let mut body = Vec::new();
    for ln in &lines[run + 1..] {
        if !ln.trim().is_empty() && ln.len() - ln.trim_start().len() < indent {
            break;
        }
        body.push(ln.get(indent..).unwrap_or(""));
    }
    Some(body.join("\n"))
}

/// A scratch directory of its own for one run.
fn scratch(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    let dir = workdir().join(format!(
        "release-{tag}-{}-{}",
        std::process::id(),
        RUNS.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the scratch directory");
    dir
}

/// The validate step run on `tag`: whether it took the tag, and the outputs it wrote.
///
/// `latest` is the workflow's input as the step sees it (`auto`, `always`, `never`, or empty for a
/// run that left the default), `published` the tags of the releases there are, and `git_ref` the
/// one the run was started from.
fn validate(
    step: &str,
    tag: &str,
    latest: &str,
    published: &str,
    git_ref: &str,
) -> (bool, BTreeMap<String, String>) {
    let dir = scratch("ver");
    let out = dir.join("github_output");
    std::fs::write(&out, "").expect("the output file");
    let ok = Command::new("sh")
        .args(["-c", step])
        .env("TAG", tag)
        .env("LATEST", latest)
        .env("PUBLISHED", published)
        .env("GITHUB_OUTPUT", &out)
        .env("GITHUB_REF", git_ref)
        .env(
            "GITHUB_REF_NAME",
            git_ref.rsplit('/').next().unwrap_or(git_ref),
        )
        .output()
        .is_ok_and(|ran| ran.status.success());
    let outputs = std::fs::read_to_string(&out)
        .unwrap_or_default()
        .lines()
        .filter_map(|ln| ln.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    (ok, outputs)
}

/// A translation from infra/packaging/version.sh, run on `version`.
fn native(function: &str, version: &str) -> String {
    let script = repo().join("infra/packaging/version.sh");
    Command::new("sh")
        .args(["-c", &format!(". \"$1\"; {function} \"$2\""), "sh"])
        .arg(&script)
        .arg(version)
        .output()
        .map(|ran| String::from_utf8_lossy(&ran.stdout).trim().to_owned())
        .unwrap_or_default()
}

fn unset(outputs: &BTreeMap<String, String>, key: &str) -> String {
    outputs
        .get(key)
        .cloned()
        .unwrap_or_else(|| "<unset>".into())
}

#[test]
fn a_release_version_is_one_every_packager_orders() {
    let mut checks = Checks::new("release-version");
    let text = workflow("release.yaml");
    let step = step_script(&text, "- id: ver").unwrap_or_default();
    checks.check(
        "the workflow still has the validate step this runs",
        !step.trim().is_empty(),
        "",
    );
    if step.trim().is_empty() {
        checks.finish("");
        return;
    }

    // A release is cut from main alone: a new tag only from a run started there, and any tag only
    // on a commit of main, which the steps after this one check
    checks.check(
        "a new tag is cut from main alone",
        text.contains(r#"[ "${GITHUB_REF}" = refs/heads/main ]"#),
        "",
    );
    checks.check(
        "a tag off main is refused",
        text.contains("compare/main...${GITHUB_SHA}"),
        "",
    );

    // tag, whether the workflow takes it, and whether it is a pre-release
    let tags: &[(&str, bool, bool)] = &[
        ("1.2.3", true, false),
        // The tag is the version itself, as in every selkies-project repository
        ("v1.2.3", false, false),
        ("2.0.0rc0", true, true),
        ("2.0.0a1", true, true),
        ("2.0.0b2", true, true),
        ("0.0.0.dev0", true, true),
        // A post-release is a release: it supersedes the version it names
        ("2.0.0.post1", true, false),
        // Valid PEP 440, but pip normalizes each of these to a different string
        ("2.0.0-rc.0", false, false),
        ("1.2.3beta1", false, false),
        ("2.0.0RC0", false, false),
        ("2.0.0rc", false, false),
        // Not the three release components a selkies version carries
        ("2.0", false, false),
        ("2.0.0.0", false, false),
        ("", false, false),
    ];
    for &(tag, want_ok, want_pre) in tags {
        let (ok, out) = validate(&step, tag, "", "", "refs/heads/main");
        let shown = if tag.is_empty() { "<empty>" } else { tag };
        checks.check(
            &format!(
                "{shown} is {}",
                if want_ok { "accepted" } else { "rejected" }
            ),
            ok == want_ok,
            if ok == want_ok {
                String::new()
            } else {
                format!("accepted={ok}")
            },
        );
        if want_ok {
            let want = if want_pre { "true" } else { "false" };
            checks.check(
                &format!(
                    "{tag} is {}",
                    if want_pre {
                        "a pre-release"
                    } else {
                        "a full release"
                    }
                ),
                out.get("prerelease").map(String::as_str) == Some(want),
                unset(&out, "prerelease"),
            );
            checks.check(
                &format!("{tag} is released as {tag}"),
                out.get("version").map(String::as_str) == Some(tag),
                unset(&out, "version"),
            );
        }
    }

    // The newest release takes the floating `latest` image tags and the "Latest" badge, and an
    // older one and a pre-release take neither, unless the run forces it; GitHub gives no
    // pre-release the badge, so a designated one is marked as a release, and is none that a
    // release is measured by
    let published = "1.2.3 1.10.0 v9.9.9 2.0.0rc1 1.9.0";
    let latest: &[(&str, &str, bool, bool)] = &[
        ("1.10.0", "", true, false),
        ("1.10.0", "auto", true, false),
        ("1.10.0.post1", "auto", true, false),
        ("2.0.0", "auto", true, false),
        ("2.0.0.post1", "auto", true, false),
        ("1.2.3", "", false, false),
        ("1.9.1", "auto", false, false),
        ("1.9.0.post1", "auto", false, false),
        ("1.9.1rc0", "auto", false, true),
        ("1.9.1", "always", true, false),
        ("2.0.0rc0", "", false, true),
        ("2.0.0rc0", "auto", false, true),
        ("2.0.0rc1", "auto", false, true),
        ("0.0.0.dev0", "auto", false, true),
        ("2.0.0rc0", "always", true, false),
        ("1.2.3", "always", true, false),
        ("1.2.3", "never", false, false),
        ("2.0.0rc0", "never", false, true),
    ];
    for &(tag, input, want_latest, want_pre) in latest {
        let (_, out) = validate(&step, tag, input, published, "refs/heads/main");
        let label = format!(
            "latest={}",
            if input.is_empty() { "default" } else { input }
        );
        checks.check(
            &format!(
                "{tag} with {label} {} the latest tags and badge",
                if want_latest { "takes" } else { "leaves" }
            ),
            out.get("latest").map(String::as_str)
                == Some(if want_latest { "true" } else { "false" }),
            unset(&out, "latest"),
        );
        checks.check(
            &format!(
                "{tag} with {label} is marked as a {}",
                if want_pre { "pre-release" } else { "release" }
            ),
            out.get("prerelease").map(String::as_str)
                == Some(if want_pre { "true" } else { "false" }),
            unset(&out, "prerelease"),
        );
    }

    let (_, out) = validate(&step, "0.1.0", "auto", "", "refs/heads/main");
    checks.check(
        "the first release of all is the latest",
        out.get("latest").map(String::as_str) == Some("true"),
        unset(&out, "latest"),
    );

    // The generated notes go on from the release before, not from a pre-release
    for (tag, want) in [
        ("2.0.0rc0", "1.10.0"),
        ("2.0.0", "1.10.0"),
        ("1.10.0", "1.9.0"),
        ("1.10.0.post1", "1.10.0"),
        ("1.9.1", "1.9.0"),
        ("1.2.3", ""),
    ] {
        let (_, out) = validate(&step, tag, "auto", published, "refs/heads/main");
        checks.check(
            &format!("the notes of {tag} go on from {want:?}"),
            out.get("previous").map(String::as_str) == Some(want),
            unset(&out, "previous"),
        );
    }

    // version, what dpkg and rpm are handed, and what apk is handed
    let packages: &[(&str, &str, &str)] = &[
        ("2.0.0", "2.0.0", "2.0.0"),
        ("2.0.0rc0", "2.0.0~rc0", "2.0.0_rc0"),
        ("2.0.0a1", "2.0.0~a1", "2.0.0_alpha1"),
        ("2.0.0b2", "2.0.0~b2", "2.0.0_beta2"),
        ("2.0.0.post1", "2.0.0.post1", "2.0.0_p1"),
        ("0.0.0.dev0", "0.0.0~dev0", "0.0.0_alpha0"),
    ];
    for &(version, tilde, alpine) in packages {
        let got = native("tilde_version", version);
        checks.check(
            &format!("dpkg and rpm build {version} as {tilde}"),
            got == tilde,
            &got,
        );
        let got = native("alpine_version", version);
        checks.check(
            &format!("apk builds {version} as {alpine}"),
            got == alpine,
            &got,
        );
    }

    // version, and what Cargo stamps into the server: the semver spelling pixelflux stamps its own
    // crate with
    let crates: &[(&str, &str)] = &[
        ("2.0.0", "2.0.0"),
        ("2.0.0rc0", "2.0.0-rc.0"),
        ("2.0.0a1", "2.0.0-alpha.1"),
        ("2.0.0b2", "2.0.0-beta.2"),
        ("2.0.0.post1", "2.0.0-post.1"),
        ("0.0.0.dev0", "0.0.0-dev.0"),
    ];
    for &(version, want) in crates {
        let got = native("crate_version", version);
        checks.check(
            &format!("the server is built as {want} for {version}"),
            got == want,
            &got,
        );
    }

    // The release names the commit the run built, which the tag is on, not the default branch's
    // head by the time the run publishes it
    checks.check(
        "the release names the commit the run built",
        text.contains("target_commitish: ${{ github.sha }}"),
        "",
    );

    // The point of the translation, on the one comparator a runner always has
    if on_path("dpkg").is_some() {
        for (older, newer) in [
            ("2.0.0~rc0", "2.0.0"),
            ("1.9.9", "2.0.0~rc0"),
            ("2.0.0~a1", "2.0.0~rc0"),
            ("2.0.0", "2.0.0.post1"),
        ] {
            let ok = Command::new("dpkg")
                .args(["--compare-versions", older, "lt", newer])
                .status()
                .is_ok_and(|s| s.success());
            checks.check(&format!("dpkg sorts {older} below {newer}"), ok, "");
        }
    } else {
        println!("note: no dpkg, leaving the package ordering to the string checks above");
    }
    checks.finish("");
}

/// The version the release files below are named for.
const VERSION: &str = "2.0.0rc0";

/// One of each kind: what the downloads of a release run leave in the artifact tree.
const DELIVERED: &[(&str, &str)] = &[
    ("a glibc bundle", "selkies-2.0.0rc0-x86_64-linux-gnu.tar.gz"),
    (
        "a musl bundle",
        "selkies-2.0.0rc0-aarch64-linux-musl.tar.gz",
    ),
    (
        "a manylinux wheel",
        "selkies-2.0.0rc0-py3-none-manylinux_2_17_x86_64.whl",
    ),
    (
        "a musllinux wheel",
        "selkies-2.0.0rc0-py3-none-musllinux_1_2_aarch64.whl",
    ),
    ("the sdist", "selkies-2.0.0rc0.tar.gz"),
    (
        "a pixelflux manylinux wheel",
        "pixelflux-2.0.0rc0-cp311-abi3-manylinux2014_x86_64.manylinux_2_17_x86_64.whl",
    ),
    (
        "a pixelflux musllinux wheel",
        "pixelflux-2.0.0rc0-cp311-abi3-musllinux_1_2_aarch64.whl",
    ),
    (
        "a pcmflux manylinux wheel",
        "pcmflux-2.0.0rc0-cp311-abi3-manylinux_2_28_aarch64.whl",
    ),
    (
        "a pcmflux musllinux wheel",
        "pcmflux-2.0.0rc0-cp311-abi3-musllinux_1_2_x86_64.whl",
    ),
    ("the x86_64 glibc executable", "selkies-2.0.0rc0-x86_64"),
    ("the aarch64 glibc executable", "selkies-2.0.0rc0-aarch64"),
    ("the x86_64 musl executable", "selkies-2.0.0rc0-x86_64-musl"),
    (
        "the aarch64 musl executable",
        "selkies-2.0.0rc0-aarch64-musl",
    ),
    ("the AppImage", "selkies-2.0.0rc0-x86_64.AppImage"),
    ("the deb", "selkies-2.0.0rc0-amd64.deb"),
    ("the rpm", "selkies-2.0.0rc0-x86_64.rpm"),
    ("the apk", "selkies-2.0.0rc0-x86_64.apk"),
    ("the pacman package", "selkies-2.0.0rc0-x86_64.pkg.tar.zst"),
    (
        "the Developer Reference",
        "selkies-2.0.0rc0-reference.tar.gz",
    ),
];

const SUMS: &str = "SHA256SUMS";

/// The body the notes step writes for a release of `version`, with notes of 2.0.0 and no others.
fn body(version: &str, prerelease: bool) -> String {
    body_of(version, prerelease, !prerelease, false)
}

/// [`body`] of a run that decided `latest` and `pypi`.
fn body_of(version: &str, prerelease: bool, latest: bool, pypi: bool) -> String {
    let step = step_script(
        &workflow("release.yaml"),
        "- name: Assemble the release notes",
    )
    .expect("the notes step");
    let work = scratch("notes");
    let notes = work.join("source/release-notes");
    std::fs::create_dir_all(&notes).expect("the notes' folder");
    std::fs::write(
        notes.join("2.0.0.md"),
        "[a](https://docs.selkies.io/2.0.0/usage#a) [b](https://docs.selkies.io/2.0.01/)\n",
    )
    .expect("the notes");
    let ran = Command::new("bash")
        .args(["-e", "-c", &step])
        .current_dir(&work)
        .env("VERSION", version)
        .env("LATEST", latest.to_string())
        .env("PYPI", pypi.to_string())
        .env("PRERELEASE", prerelease.to_string())
        .env("WINDOWS", "success")
        .env("CLIENT", "")
        .env("CLIENT_MISSING", "")
        .env("PRERELEASE_NOTICE", "SECURITY")
        .env("WINDOWS_NOTICE", "WINDOWS")
        .output()
        .expect("bash");
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let body = std::fs::read_to_string(work.join("release-body.md")).expect("the body");
    let _ = std::fs::remove_dir_all(&work);
    body
}

#[test]
fn a_pre_release_has_its_releases_notes_with_links_of_its_own() {
    let last = body("2.0.0", false);
    assert!(last.contains("docs.selkies.io/2.0.0/usage#a"), "{last}");
    assert!(!last.contains("SECURITY"), "{last}");
    let early = body("2.0.0rc1", true);
    let seen = early
        .lines()
        .find(|line| !line.is_empty() && !line.starts_with("<!--"));
    assert_eq!(seen, Some("SECURITY"), "{early}");
    assert!(early.contains("SELKIES_VERSION=2.0.0rc1 sh"), "{early}");
    assert!(
        early.contains("docs.selkies.io/2.0.0rc1/usage#a"),
        "{early}"
    );
    assert!(!early.contains("docs.selkies.io/2.0.0/"), "{early}");
    assert!(early.contains("docs.selkies.io/2.0.01/"), "{early}");
}

/// What the read step of release-published.yaml takes from a release with these notes, as
/// `(latest, pypi)`, with a `gh` that answers with them.
fn read_back(notes: &str) -> (String, String) {
    let step = step_script(
        &workflow("release-published.yaml"),
        "- name: Read its tag, kind, and the run's line",
    )
    .expect("the read step");
    let work = scratch("read");
    let answer = serde_json::json!({"isDraft": false, "isPrerelease": false, "body": notes});
    std::fs::write(work.join("answer.json"), answer.to_string()).expect("the answer");
    std::fs::write(work.join("output"), "").expect("the output file");
    let ran = Command::new("bash")
        .args(["-e", "-c", &format!("gh() {{ cat answer.json; }}\n{step}")])
        .current_dir(&work)
        .env("TAG", "2.0.0")
        .env("GITHUB_REPOSITORY", "o/r")
        .env("GITHUB_OUTPUT", work.join("output"))
        .output()
        .expect("bash");
    let error = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{error}");
    let output = std::fs::read_to_string(work.join("output")).expect("the output");
    let _ = std::fs::remove_dir_all(&work);
    let value = |name: &str| {
        let line = output.lines().find_map(|line| line.strip_prefix(name));
        line.expect("the output's line").to_owned()
    };
    (value("latest="), value("pypi="))
}

#[test]
fn a_published_release_follows_the_line_its_run_wrote() {
    let line = |latest: bool, pypi: bool| {
        format!("<!-- selkies-release: latest={latest} --><!-- selkies-release: pypi={pypi} -->")
    };
    for (latest, pypi) in [(true, true), (true, false), (false, true), (false, false)] {
        let decided = (latest.to_string(), pypi.to_string());
        let notes = body_of("2.0.0", false, latest, pypi);
        assert_eq!(read_back(&notes), decided);
        // As the release page's form saves them.
        assert_eq!(read_back(&notes.replace('\n', "\r\n")), decided);
        let below = format!("{notes}\n* A line with {}", line(!latest, !pypi));
        assert_eq!(read_back(&below), decided, "a line of the notes decides");
    }
    let undecided = (String::new(), "false".to_owned());
    assert_eq!(read_back(""), undecided);
    let below = format!("## What's Changed\n* {}", line(true, true));
    assert_eq!(read_back(&below), undecided, "notes no run wrote");
}

/// The file names the collect step leaves for the release, given `names`, each file holding its
/// own name, and the SHA-256 sums it lists, by name; the step's error where it failed.
///
/// The step notes a release without the Windows files in the job's summary, and gets a file of its
/// own for that: outside a CI runner there is no summary to write to, and on one the notes would go
/// into that of the job running this test.
fn released(
    step: &str,
    names: &[String],
) -> Result<(Vec<String>, BTreeMap<String, String>), String> {
    let work = scratch("assets");
    let arts = work.join("release-artifacts/one-job");
    std::fs::create_dir_all(&arts).expect("the artifact tree");
    for name in names {
        std::fs::write(arts.join(name), name).expect("an artifact");
    }
    let ran = Command::new("bash")
        .args(["-e", "-c", step])
        .current_dir(&work)
        .env("VERSION", VERSION)
        .env("GITHUB_STEP_SUMMARY", work.join("summary.md"))
        .output()
        .map_err(|e| e.to_string())?;
    if !ran.status.success() {
        let err = String::from_utf8_lossy(&ran.stderr);
        return Err(err
            .chars()
            .rev()
            .take(200)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect());
    }
    let release = work.join("release");
    let mut on_release: Vec<String> = std::fs::read_dir(&release)
        .map(|dir| {
            dir.filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    on_release.sort();
    let sums = std::fs::read_to_string(release.join(SUMS))
        .unwrap_or_default()
        .lines()
        .filter_map(|ln| ln.split_once("  "))
        .map(|(digest, name)| (name.to_owned(), digest.to_owned()))
        .collect();
    let _ = std::fs::remove_dir_all(&work);
    Ok((on_release, sums))
}

fn sha256_hex(data: &[u8]) -> String {
    let ran = Command::new("sha256sum")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child.stdin.take().expect("stdin").write_all(data)?;
            child.wait_with_output()
        })
        .expect("sha256sum");
    String::from_utf8_lossy(&ran.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn a_release_carries_its_deliverables_and_nothing_else() {
    let mut checks = Checks::new("release-assets");
    let release = workflow("release.yaml");
    let steps = [
        "- name: Collect release files",
        "- name: List the checksums",
    ]
    .map(|name| step_script(&release, name).unwrap_or_default());
    let there = steps.iter().all(|step| !step.trim().is_empty());
    checks.check(
        "the workflow still has the collect and the checksums steps this runs",
        there,
        "",
    );
    if !there {
        checks.finish("");
        return;
    }
    let step = steps.join("\n");
    let delivered: Vec<String> = DELIVERED.iter().map(|(_, n)| (*n).to_owned()).collect();
    let (on_release, sums) = match released(&step, &delivered) {
        Ok(found) => found,
        Err(e) => {
            checks.check("the collect step runs", false, e);
            (Vec::new(), BTreeMap::new())
        }
    };
    for (label, name) in DELIVERED {
        checks.check(
            &format!("a release carries {label}"),
            on_release.iter().any(|n| n == name),
            name,
        );
    }
    checks.check(
        "a release carries its files' SHA-256 sums",
        on_release.iter().any(|n| n == SUMS),
        "",
    );
    let listed: Vec<&String> = sums.keys().collect();
    let mut wanted: Vec<&String> = delivered.iter().collect();
    wanted.sort();
    let odd: Vec<&String> = listed
        .iter()
        .filter(|n| !wanted.contains(n))
        .chain(wanted.iter().filter(|n| !listed.contains(n)))
        .copied()
        .collect();
    checks.check(
        "the sums list every file delivered and nothing else",
        listed == wanted,
        format!("{odd:?}"),
    );
    checks.check(
        "each sum is its file's",
        delivered.iter().all(|name| {
            sums.get(name)
                .is_some_and(|d| *d == sha256_hex(name.as_bytes()))
        }),
        "",
    );
    let extra: Vec<&String> = on_release
        .iter()
        .filter(|n| !delivered.contains(n) && n.as_str() != SUMS)
        .collect();
    let mut expected: Vec<String> = delivered.clone();
    expected.push(SUMS.to_owned());
    expected.sort();
    checks.check(
        "nothing else reaches the release",
        on_release == expected,
        format!("{extra:?}"),
    );
    // What else a run can leave, should a download take it: each stops the release rather than
    // being released (2.3.0 carried a capture library's build image, a gigabyte)
    let digest_placeholder = "a".repeat(64);
    let stray: [(&str, &str); 6] = [
        ("a capture library's build image", "image.tar.zst"),
        (
            "an image build record",
            "selkies-project~selkies~8M3GBU.dockerbuild",
        ),
        (
            "an image list",
            "selkies-2.0.0rc0-images-ubuntu26.04-amd64.txt",
        ),
        ("the bundles' web client", "selkies-web-client.tar"),
        ("an image-digest placeholder", &digest_placeholder),
        ("another version's package", "selkies-1.9.9-x86_64.apk"),
    ];
    for (label, name) in stray {
        let mut names = delivered.clone();
        names.push(name.to_owned());
        checks.check(
            &format!("a run that leaves {label} releases nothing"),
            released(&step, &names).is_err(),
            name,
        );
    }
    for (label, name) in DELIVERED {
        let names: Vec<String> = delivered.iter().filter(|n| n != name).cloned().collect();
        checks.check(
            &format!("a run without {label} releases nothing"),
            released(&step, &names).is_err(),
            name,
        );
    }
    checks.finish("");
}

/// Artifacts a release run or a push to main leaves, one of each family, and whether a release
/// takes it: the release files, against the run's own artifacts.
const RUN_ARTIFACTS: &[(&str, bool)] = &[
    ("selkies-wheel", true),
    ("selkies-reference", true),
    ("bundle-glibc-x86_64", true),
    ("bundle-musl-aarch64", true),
    ("executable-glibc-aarch64", true),
    ("executable-musl-x86_64", true),
    ("deb-x86_64", true),
    ("rpm-aarch64", true),
    ("apk-x86_64", true),
    ("arch-x86_64", true),
    ("appimage-aarch64", true),
    ("pixelflux-wheels-cp311-manylinux_x86_64", true),
    ("pcmflux-wheels-cp311-musllinux_aarch64", true),
    ("selkies-wheel-glibc-x86_64", false),
    ("bundle-web-client", false),
    ("pixelflux-deps-manylinux_aarch64", false),
    ("pcmflux-deps-musllinux_x86_64", false),
    ("digest-base-ubuntu26.04-amd64", false),
    ("digest-debiantrixie-arm64", false),
    ("digest-coturn-amd64", false),
    ("images-ubuntu26.04-amd64", false),
    ("selkies-project~selkies~1FAD09.dockerbuild", false),
    ("suite-logs-1", false),
    ("suites-camera", false),
];

/// Whether the artifact `name` matches `pattern` as download-artifact reads the patterns these
/// workflows write: `*` for any run of characters, `{a,b}` for either.
fn glob(pattern: &str, name: &str) -> bool {
    if let Some(open) = pattern.find('{') {
        let Some(close) = pattern[open..].find('}').map(|at| open + at) else {
            return false;
        };
        return pattern[open + 1..close].split(',').any(|alt| {
            glob(
                &format!("{}{alt}{}", &pattern[..open], &pattern[close + 1..]),
                name,
            )
        });
    }
    match pattern.split_once('*') {
        None => pattern == name,
        Some((head, rest)) => name.strip_prefix(head).is_some_and(|tail| {
            (0..=tail.len()).any(|at| tail.is_char_boundary(at) && glob(rest, &tail[at..]))
        }),
    }
}

/// What each download-artifact step of a job takes: the artifact it names or the pattern it
/// matches them by, `None` for one that takes every artifact of the run.
fn downloads(body: &str) -> Vec<Option<String>> {
    let lines: Vec<&str> = body.lines().collect();
    let mut found = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        if !line.contains("uses: actions/download-artifact@") {
            continue;
        }
        let mut takes = None;
        for next in &lines[at + 1..] {
            let key = next.trim_start();
            if key.starts_with("- ") {
                break;
            }
            if let Some(value) = key
                .strip_prefix("name:")
                .or_else(|| key.strip_prefix("pattern:"))
            {
                let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
                if !value.is_empty() && value != "*" {
                    takes = Some(value.to_owned());
                }
            }
        }
        found.push(takes);
    }
    found
}

/// The release and the pre-release each main commit gets take the artifacts that hold release
/// files by name, never a run's every artifact: 2.3.0 took them all, and shipped what a job had
/// uploaded for the next one.
#[test]
fn releases_download_their_files_and_no_other_artifact() {
    let mut checks = Checks::new("release-downloads");
    for (file, name, reference) in [
        ("release.yaml", "release", true),
        ("ci.yaml", "pre-release", false),
    ] {
        let takes = downloads(job(&workflow(file), name));
        checks.check(
            &format!("{file} {name} downloads artifacts"),
            !takes.is_empty(),
            "",
        );
        checks.check(
            &format!("{file} {name} takes no run's every artifact"),
            takes.iter().all(Option::is_some),
            "",
        );
        let patterns: Vec<&str> = takes.iter().flatten().map(String::as_str).collect();
        for &(artifact, release_file) in RUN_ARTIFACTS {
            // The pre-release carries no Developer Reference: the site carries main's as pages
            let wanted = release_file && (reference || artifact != "selkies-reference");
            let taken = patterns.iter().any(|pattern| glob(pattern, artifact));
            let verb = if wanted { "takes" } else { "leaves" };
            checks.check(
                &format!("{file} {name} {verb} {artifact}"),
                taken == wanted,
                if taken == wanted {
                    String::new()
                } else {
                    format!("{patterns:?}")
                },
            );
        }
    }
    checks.finish("");
}

/// The body of the job `name` of a workflow: its lines up to the next job.
fn job<'a>(source: &'a str, name: &str) -> &'a str {
    let head = format!("  {name}:\n");
    let start = source
        .match_indices(&head)
        .find(|&(at, _)| at == 0 || source.as_bytes()[at - 1] == b'\n')
        .map(|(at, _)| at + head.len())
        .unwrap_or_else(|| panic!("workflow has no {name} job"));
    let rest = &source[start..];
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let is_job = line.len() > 3
            && line.starts_with("  ")
            && !line.starts_with("   ")
            && line.trim_end().ends_with(':')
            && line.trim().trim_end_matches(':').bytes().all(job_id_byte);
        if is_job {
            break;
        }
        offset += line.len();
    }
    &rest[..offset]
}

/// A byte of a job id as the workflows spell them: lowercase, digits, `-` and `_`.
fn job_id_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'
}

/// The ids of a workflow's jobs, in order.
fn job_names(source: &str) -> Vec<&str> {
    let at = source.find("\njobs:\n").expect("a jobs: key") + "\njobs:\n".len();
    source[at..]
        .lines()
        .filter_map(|ln| ln.strip_prefix("  ")?.strip_suffix(':'))
        .filter(|name| !name.is_empty() && name.bytes().all(job_id_byte))
        .collect()
}

/// The token a `permissions:` block at `indent` spaces of `text` grants: each scope it names at
/// 0, 1 or 2 for none, read or write, and `*` for every scope `{}`, `read-all` or `write-all`
/// sets at once. `None` when `text` has no block at that indent.
fn permissions(text: &str, indent: usize) -> Option<BTreeMap<String, u8>> {
    let key = format!("{}permissions:", " ".repeat(indent));
    let lines: Vec<&str> = text.lines().collect();
    let at = lines.iter().position(|ln| ln.starts_with(&key))?;
    let level = |word: &str| match word {
        "none" => 0,
        "read" => 1,
        "write" => 2,
        other => panic!("permissions: unread level {other:?}"),
    };
    let mut scopes = BTreeMap::new();
    let inline = lines[at][key.len()..]
        .split('#')
        .next()
        .unwrap_or("")
        .trim();
    let all = match inline {
        "" => None,
        "{}" => Some(0),
        "read-all" => Some(1),
        "write-all" => Some(2),
        other => panic!("permissions: unread value {other:?}"),
    };
    if let Some(all) = all {
        scopes.insert("*".to_owned(), all);
        return Some(scopes);
    }
    for ln in &lines[at + 1..] {
        let body = ln.trim();
        if body.is_empty() || body.starts_with('#') {
            continue;
        }
        if ln.len() - ln.trim_start().len() <= indent {
            break;
        }
        let (scope, value) = body
            .split_once(':')
            .unwrap_or_else(|| panic!("permissions: unread line {body:?}"));
        let value = value.split('#').next().unwrap_or("").trim();
        scopes.insert(scope.trim().to_owned(), level(value));
    }
    Some(scopes)
}

/// The one-line `if: ${{ … }}` gate of the job `name`.
fn gate(source: &str, name: &str) -> String {
    job(source, name)
        .lines()
        .find_map(|ln| {
            ln.strip_prefix("    if: ${{ ")
                .and_then(|rest| rest.strip_suffix(" }}"))
        })
        .unwrap_or_else(|| panic!("{name} has no one-line job gate"))
        .to_owned()
}

/// The value of a GitHub Actions expression.
#[derive(Clone, Debug, PartialEq)]
enum Value {
    Null,
    Bool(bool),
    Str(String),
}

impl Value {
    fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Str(s) => !s.is_empty(),
        }
    }
}

/// The subset of GitHub Actions expressions the workflows' gates use: literals, context
/// properties, `==`, `!=`, `!`, `&&`, `||`, parentheses, `startsWith` and `cancelled`, with
/// GitHub's semantics (`&&` and `||` yield an operand, strings compare ignoring case).
struct Expression<'a> {
    tokens: Vec<&'a str>,
    at: usize,
    context: &'a BTreeMap<&'a str, Value>,
}

fn tokenize(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        let start = i;
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'\'' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'\'' {
                i += 1;
            }
            i += 1;
        } else if text[i..].starts_with("&&")
            || text[i..].starts_with("||")
            || text[i..].starts_with("==")
            || text[i..].starts_with("!=")
        {
            i += 2;
        } else if b"()!,".contains(&c) {
            i += 1;
        } else {
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || b"._-".contains(&bytes[i]))
            {
                i += 1;
            }
            assert!(i > start, "unexpected {:?} in {text}", c as char);
        }
        tokens.push(&text[start..i.min(bytes.len())]);
    }
    tokens
}

impl Expression<'_> {
    fn peek(&self) -> Option<&str> {
        self.tokens.get(self.at).copied()
    }

    fn take(&mut self, token: &str) -> bool {
        if self.peek() == Some(token) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn or(&mut self) -> Value {
        let mut left = self.and();
        while self.take("||") {
            let right = self.and();
            if !left.truthy() {
                left = right;
            }
        }
        left
    }

    fn and(&mut self) -> Value {
        let mut left = self.unary();
        while self.take("&&") {
            let right = self.unary();
            if left.truthy() {
                left = right;
            }
        }
        left
    }

    fn unary(&mut self) -> Value {
        if self.take("!") {
            return Value::Bool(!self.unary().truthy());
        }
        let left = self.primary();
        for (op, equal) in [("==", true), ("!=", false)] {
            if self.take(op) {
                let right = self.primary();
                let same = match (&left, &right) {
                    (Value::Str(a), Value::Str(b)) => a.eq_ignore_ascii_case(b),
                    (a, b) => a == b,
                };
                return Value::Bool(same == equal);
            }
        }
        left
    }

    fn primary(&mut self) -> Value {
        let token = self.peek().expect("an operand").to_owned();
        self.at += 1;
        if token == "(" {
            let inner = self.or();
            assert!(self.take(")"), "an unclosed parenthesis");
            return inner;
        }
        if let Some(quoted) = token.strip_prefix('\'') {
            return Value::Str(quoted.trim_end_matches('\'').to_owned());
        }
        match token.as_str() {
            "true" => return Value::Bool(true),
            "false" => return Value::Bool(false),
            "null" => return Value::Null,
            _ => {}
        }
        if self.take("(") {
            let mut args = Vec::new();
            while !self.take(")") {
                args.push(self.or());
                self.take(",");
            }
            return match (token.as_str(), args.as_slice()) {
                ("cancelled", []) => Value::Bool(false),
                ("startsWith", [Value::Str(s), Value::Str(prefix)]) => Value::Bool(
                    s.to_ascii_lowercase()
                        .starts_with(&prefix.to_ascii_lowercase()),
                ),
                ("startsWith", [_, _]) => Value::Bool(false),
                (name, _) => panic!("no function {name} in the evaluated subset"),
            };
        }
        self.context
            .get(token.as_str())
            .cloned()
            .unwrap_or(Value::Null)
    }
}

fn evaluate(expression: &str, context: &BTreeMap<&str, Value>) -> bool {
    let mut parsed = Expression {
        tokens: tokenize(expression),
        at: 0,
        context,
    };
    let value = parsed.or();
    assert!(
        parsed.peek().is_none(),
        "{expression}: trailing {:?}",
        parsed.peek()
    );
    value.truthy()
}

/// Whether a gate lets a job run in an event context.
///
/// A called workflow sees its caller's event, so `event` is `push` or `workflow_dispatch` and
/// never `workflow_call`; `release` is the `workflow_call` input a standalone dispatch does not
/// declare (`None`). The jobs a gate needs succeeded and the run is not cancelled.
fn runs(
    expression: &str,
    event: &str,
    git_ref: &str,
    tag_prefix: &str,
    release: Option<bool>,
    repository: &str,
) -> bool {
    let ref_name = git_ref
        .strip_prefix("refs/heads/")
        .or_else(|| git_ref.strip_prefix("refs/tags/"))
        .unwrap_or(git_ref);
    let context = BTreeMap::from([
        ("github.event_name", Value::Str(event.into())),
        ("github.ref", Value::Str(git_ref.into())),
        ("github.ref_name", Value::Str(ref_name.into())),
        ("github.repository", Value::Str(repository.into())),
        ("inputs.tag_prefix", Value::Str(tag_prefix.into())),
        ("inputs.release", release.map_or(Value::Null, Value::Bool)),
        ("needs.bundles.result", Value::Str("success".into())),
    ]);
    evaluate(expression, &context)
}

/// A gate case: its label, the event, the ref, the `tag_prefix` input, the `release` input, and
/// whether the job runs.
type GateCase = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    Option<bool>,
    bool,
);

const CANONICAL: &str = "selkies-project/selkies";

/// What an image is tagged as, by the step that pushes its manifests: each flavor's own names,
/// and those without a suffix for the default flavor alone.
#[test]
fn an_image_has_its_flavors_names_and_the_default_flavor_the_short_ones_too() {
    let images = workflow("images.yaml");
    let script = step_script(&images, "- name: Create and push the multi-arch manifests")
        .expect("the step that pushes the manifests");
    let default = images
        .lines()
        .find_map(|ln| ln.strip_prefix("  DEFAULT_FLAVOR: "))
        .expect("the default flavor");
    let work = scratch("tags");
    std::fs::create_dir_all(work.join("bin")).expect("the scratch directory");
    let docker = work.join("bin/docker");
    std::fs::write(&docker, "#!/bin/sh\n").expect("the stand-in for docker");
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&docker, mode).expect("its mode");
    let path = std::env::var("PATH").unwrap_or_default();
    let pushed = |prefix: &str, floating: &str, flavor: &str| -> Vec<String> {
        let ran = Command::new("bash")
            .args(["-c", &script])
            .env("PATH", format!("{}:{path}", work.join("bin").display()))
            .env("GITHUB_WORKSPACE", repo())
            .env("PUSH_RETRY_DELAY", "0")
            .env("BASE_IMAGE_NAME", "base")
            .env("IMAGE_NAME", "desktop")
            .env("DEFAULT_FLAVOR", default)
            .env("TAG_PREFIX", prefix)
            .env("FLOATING_TAGS", floating)
            .env("FLAVOR", flavor)
            .output()
            .expect("bash");
        assert!(ran.status.success(), "{ran:?}");
        String::from_utf8_lossy(&ran.stdout)
            .lines()
            .filter_map(|ln| ln.strip_prefix("pushed: "))
            .flat_map(|tags| tags.split_whitespace().filter(|word| *word != "-t"))
            .filter_map(|tag| tag.strip_prefix("desktop:"))
            .map(str::to_owned)
            .collect()
    };
    let suffixed = |names: &[&str], flavor: &str, short: bool| -> Vec<String> {
        let own = |name: &&str| {
            let mut tags = vec![format!("{name}-{flavor}")];
            tags.extend(short.then(|| (*name).to_owned()));
            tags
        };
        names.iter().flat_map(own).collect()
    };
    for (what, prefix, floating, names) in [
        ("a push to main", "main", "true", &["main"][..]),
        ("a release", "2.4.0", "false", &["2.4.0"]),
        ("a dispatch for both", "2.4.0", "true", &["2.4.0", "latest"]),
    ] {
        for (flavor, short) in [(default, true), ("another", false)] {
            assert_eq!(
                pushed(prefix, floating, flavor),
                suffixed(names, flavor, short),
                "{what}, {flavor}"
            );
        }
    }
    assert!(
        images.contains(&format!("flavor: [{default}, ")),
        "the default flavor is one that is published"
    );
}

/// What the step that moves the images' `latest` tags has docker do for a published release, with the
/// run's decision as the notes carry it, the badge GitHub gives, and the one image that is missing.
fn moved(latest: &str, badge: &str, missing: &str) -> (bool, Vec<String>) {
    let script = step_script(
        &workflow("release-published.yaml"),
        "- name: Point the latest tags at the release's images",
    )
    .expect("the step that moves the tags");
    let work = scratch("moved");
    std::fs::create_dir_all(work.join("bin")).expect("the scratch directory");
    for (name, body) in [
        ("gh", "echo \"$BADGE\""),
        (
            "docker",
            "case \"$*\" in *inspect\\ r/$MISSING) exit 1 ;; *create*) echo \"$*\" >> \"$CALLS\" ;; esac",
        ),
    ] {
        let program = work.join("bin").join(name);
        std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).expect("a stand-in");
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&program, mode).expect("its mode");
    }
    let path = std::env::var("PATH").unwrap_or_default();
    let calls = work.join("calls");
    std::fs::write(&calls, "").expect("the calls");
    let flavors = workflow("release-published.yaml")
        .lines()
        .find_map(|ln| ln.strip_prefix("          FLAVORS: ").map(str::to_owned))
        .expect("the flavors");
    let ran = Command::new("bash")
        .args(["-c", &script])
        .current_dir(repo())
        .env("PATH", format!("{}:{path}", work.join("bin").display()))
        .env("PUSH_RETRY_DELAY", "0")
        .env("GITHUB_REPOSITORY", "o/r")
        .env("REGISTRY_NAMESPACE", "r")
        .env("FLAVORS", flavors)
        .env("TAG", "2.4.0")
        .env("LATEST", latest)
        .env("BADGE", badge)
        .env("MISSING", missing)
        .env("CALLS", &calls)
        .output()
        .expect("bash");
    let calls = std::fs::read_to_string(&calls).expect("the calls");
    let _ = std::fs::remove_dir_all(&work);
    let pairs = calls.lines().map(|call| {
        call.trim_start_matches("buildx imagetools create -t ")
            .to_owned()
    });
    (ran.status.success(), pairs.collect())
}

/// A release that is not published, for whatever reason, leaves `latest` on the last one that is.
#[test]
fn the_images_latest_tags_move_once_the_release_is_published() {
    assert!(
        job(&workflow("release.yaml"), "images").contains("\n      floating_tags: false\n"),
        "a release's own run moves none"
    );
    let all = [
        "r/coturn:latest r/coturn:2.4.0",
        "r/turn-rest:latest r/turn-rest:2.4.0",
        "r/base:latest r/base:2.4.0",
        "r/base:latest-ubuntu26.04 r/base:2.4.0-ubuntu26.04",
        "r/base:latest-debiantrixie r/base:2.4.0-debiantrixie",
        "r/desktop:latest r/desktop:2.4.0",
        "r/desktop:latest-ubuntu26.04 r/desktop:2.4.0-ubuntu26.04",
        "r/desktop:latest-debiantrixie r/desktop:2.4.0-debiantrixie",
    ];
    let all: Vec<String> = all.map(str::to_owned).to_vec();
    let built = workflow("images.yaml");
    assert!(built.contains("flavor: [ubuntu26.04, debiantrixie]"));
    assert_eq!(moved("true", "2.3.1", "none"), (true, all.clone()));
    assert_eq!(moved("false", "2.4.0", "none"), (true, Vec::new()));
    assert_eq!(moved("", "2.4.0", "none"), (true, all), "the badge's");
    assert_eq!(moved("", "2.5.0", "none"), (true, Vec::new()));
    let missing = "desktop:2.4.0-debiantrixie";
    assert_eq!(
        moved("true", "", missing),
        (false, Vec::new()),
        "none moves"
    );
}

/// What a job's `needs:` line names.
fn needs(source: &str, name: &str) -> Vec<String> {
    job(source, name)
        .lines()
        .find_map(|ln| ln.strip_prefix("    needs: "))
        .map(|list| {
            list.trim_matches(['[', ']'])
                .split(',')
                .map(|item| item.trim().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn release_jobs_run_where_and_in_the_order_they_should() {
    let mut checks = Checks::new("release-guards");
    let images = workflow("images.yaml");
    for name in ["build", "addons"] {
        let expression = gate(&images, name);
        let cases: &[GateCase] = &[
            (
                "main CI call",
                "push",
                "refs/heads/main",
                "main",
                Some(false),
                true,
            ),
            (
                "main dispatch",
                "workflow_dispatch",
                "refs/heads/main",
                "main",
                None,
                true,
            ),
            (
                "manual release from main",
                "workflow_dispatch",
                "refs/heads/main",
                "2.0.0rc0",
                Some(true),
                true,
            ),
            (
                "pushed-tag release",
                "push",
                "refs/tags/2.0.0rc0",
                "2.0.0rc0",
                Some(true),
                true,
            ),
            (
                "release dispatched from its tag",
                "workflow_dispatch",
                "refs/tags/2.0.0rc0",
                "2.0.0rc0",
                Some(true),
                true,
            ),
            (
                "standalone tag dispatch",
                "workflow_dispatch",
                "refs/tags/2.0.0rc0",
                "2.0.0rc0",
                None,
                false,
            ),
            (
                "tag call with an empty prefix",
                "push",
                "refs/tags/2.0.0rc0",
                "",
                Some(true),
                false,
            ),
            (
                "tag call with a mismatched prefix",
                "push",
                "refs/tags/2.0.0rc0",
                "latest",
                Some(true),
                false,
            ),
            (
                "non-main branch call",
                "push",
                "refs/heads/topic",
                "main",
                Some(false),
                false,
            ),
        ];
        for &(label, event, git_ref, prefix, release, expected) in cases {
            let release_shown = release.map_or("None".to_owned(), |b| {
                if b { "True".into() } else { "False".into() }
            });
            checks.check(
                &format!("{name}: {label}"),
                runs(&expression, event, git_ref, prefix, release, CANONICAL) == expected,
                format!(
                    "event={event} ref={git_ref} tag_prefix={prefix:?} release={release_shown}"
                ),
            );
        }
        checks.check(
            &format!("{name}: component checkout never publishes canonical images"),
            !runs(
                &expression,
                "push",
                "refs/heads/main",
                "main",
                Some(false),
                "selkies-project/pixelflux",
            ),
            "",
        );
    }
    // The video build also waits on the bundles its images carry; past that, both build on the
    // same releases
    let build = gate(&images, "build");
    let build_release = build
        .strip_prefix("!cancelled() && needs.bundles.result != 'failure' && ")
        .unwrap_or(&build);
    checks.check(
        "video and addon jobs use the same release gate",
        build_release == gate(&images, "addons"),
        "",
    );
    let cleanup = gate(&images, "cleanup");
    checks.check(
        "tag releases leave registry cleanup alone",
        !runs(
            &cleanup,
            "push",
            "refs/tags/2.0.0rc0",
            "2.0.0rc0",
            Some(true),
            CANONICAL,
        ),
        "",
    );
    checks.check(
        "main builds retain registry cleanup",
        runs(
            &cleanup,
            "push",
            "refs/heads/main",
            "main",
            Some(false),
            CANONICAL,
        ),
        "",
    );
    checks.check(
        "component builds never prune canonical images",
        !runs(
            &cleanup,
            "push",
            "refs/heads/main",
            "main",
            Some(false),
            "selkies-project/pcmflux",
        ),
        "",
    );

    let restricted = format!("github.repository == '{CANONICAL}'");
    for name in ["merge", "addons-merge"] {
        checks.check(
            &format!("{name} is restricted to canonical Selkies"),
            job(&images, name).contains(&restricted),
            "",
        );
    }
    for (file, names) in [
        ("ci.yaml", &["images", "pre-release"][..]),
        ("docs.yaml", &["publish"][..]),
        ("release.yaml", &["check"][..]),
        ("devcontainer-feature.yaml", &["publish"][..]),
        ("build-reference.yaml", &["attach"][..]),
    ] {
        let source = workflow(file);
        for name in names {
            checks.check(
                &format!("{file} {name} is restricted to canonical Selkies"),
                job(&source, name).contains(&restricted),
                "",
            );
        }
    }
    let scheduled =
        format!("github.event_name != 'schedule' || github.repository == '{CANONICAL}'");
    for (file, names) in [
        (
            "tests.yaml",
            &["unit", "server-unit", "wheel", "wheels", "suites"][..],
        ),
        ("fuzz.yaml", &["fuzz"][..]),
        ("browserstack.yaml", &["credentials"][..]),
    ] {
        let source = workflow(file);
        for name in names {
            checks.check(
                &format!("{file} {name} schedules only in canonical Selkies"),
                job(&source, name).contains(&scheduled),
                "",
            );
        }
    }

    let published = workflow("release-published.yaml");
    for name in [
        "read",
        "latest",
        "images",
        "pypi-pcmflux",
        "pypi-pixelflux",
        "pypi",
    ] {
        checks.check(
            &format!("published {name} is restricted to canonical Selkies"),
            job(&published, name).contains(&restricted),
            "",
        );
    }
    let order: Vec<(&str, Vec<String>)> = ["pypi-pcmflux", "pypi-pixelflux", "pypi"]
        .into_iter()
        .map(|name| (name, needs(&published, name)))
        .collect();
    checks.check(
        "PCM wheels publish first",
        order[0].1 == ["read"] && order[1].1 == ["read", "pypi-pcmflux"],
        format!("{order:?}"),
    );
    checks.check(
        "Selkies publishes after PCM and PixelFlux",
        order[2].1 == ["read", "pypi-pixelflux"],
        format!("{order:?}"),
    );

    let ci = workflow("ci.yaml");
    let native = job(&ci, "native-tests");
    let step = native
        .split("\n      - ")
        .find(|s| s.starts_with("name: Test the non-GPL pixelflux configuration\n"));
    let condition = step.and_then(|s| {
        s.lines()
            .find_map(|ln| ln.strip_prefix("        if: "))
            .map(str::to_owned)
    });
    for arch in ["x86_64", "aarch64"] {
        let selected = step.is_some()
            && condition.as_deref().is_none_or(|expression| {
                let expression = expression
                    .trim()
                    .trim_start_matches("${{")
                    .trim_end_matches("}}");
                evaluate(
                    expression,
                    &BTreeMap::from([("matrix.arch", Value::Str(arch.into()))]),
                )
            });
        checks.check(&format!("non-GPL tests run on {arch}"), selected, "");
    }
    checks.finish("");
}

/// GitHub refuses a run at startup, every job of it, when a workflow it calls holds a job asking
/// for more of the token than the calling job grants, a job whose gate leaves it out of that call
/// included; actionlint does not see it. A release was refused so when build-reference.yaml's
/// attach, which runs from the Actions tab alone, asked for write scopes release.yaml's reference
/// job did not grant. Each calling job grants its own permissions, else its workflow's; a called
/// job asks for its own, else its workflow's, else takes the grant as it is. A grant passed on
/// down a further call is held by that call's own check.
#[test]
fn every_called_workflow_asks_for_no_more_than_its_callers_grant() {
    let mut checks = Checks::new("called-permissions");
    let mut files: Vec<String> = std::fs::read_dir(repo().join(".github/workflows"))
        .expect("the workflows")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".yaml") || name.ends_with(".yml"))
        .collect();
    files.sort();
    const LEVELS: [&str; 3] = ["none", "read", "write"];
    let mut calls = 0;
    for file in &files {
        let source = workflow(file);
        let top = permissions(&source, 0);
        for name in job_names(&source) {
            let body = job(&source, name);
            let Some(callee) = body
                .lines()
                .find_map(|ln| ln.strip_prefix("    uses: ./.github/workflows/"))
            else {
                continue;
            };
            let callee = callee.split('#').next().unwrap_or("").trim();
            calls += 1;
            let granted = permissions(body, 4).or_else(|| top.clone());
            checks.check(
                &format!("{file} {name} declares the token it passes {callee}"),
                granted.is_some(),
                "",
            );
            let Some(granted) = granted else {
                continue;
            };
            let grants = |scope: &str| {
                granted
                    .get(scope)
                    .or_else(|| granted.get("*"))
                    .copied()
                    .unwrap_or(0)
            };
            let called = workflow(callee);
            let called_top = permissions(&called, 0);
            for asker in job_names(&called) {
                let Some(asks) = permissions(job(&called, asker), 4).or_else(|| called_top.clone())
                else {
                    continue;
                };
                let beyond: Vec<String> = asks
                    .iter()
                    .filter(|&(scope, &level)| level > grants(scope))
                    .map(|(scope, &level)| {
                        format!(
                            "{scope}: {} where it grants {}",
                            LEVELS[usize::from(level)],
                            LEVELS[usize::from(grants(scope))]
                        )
                    })
                    .collect();
                checks.check(
                    &format!("{file} {name} grants {callee} {asker} what it asks"),
                    beyond.is_empty(),
                    beyond.join(", "),
                );
            }
        }
    }
    checks.check("the workflows make calls", calls > 0, calls);
    checks.finish("");
}
