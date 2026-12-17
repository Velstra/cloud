//! The acceptance matrix in `docs/acceptance/`, kept honest.
//!
//! The matrix is the one place that says what has been verified about the
//! platform as a whole and what has not. A matrix nobody checks drifts in
//! the direction that flatters it: a test is renamed and its row still points
//! at the old name, a row loses its evidence field and reads as if it had
//! some, a workflow the issue named quietly has no row at all. This test turns
//! each of those into a red build.
//!
//! It parses `matrix.toml` itself rather than taking a TOML dependency. The
//! file is written in a deliberately small subset — top-level keys, `[[row]]`
//! tables, strings and one-line string arrays — and anything outside that
//! subset fails here with the line number, so the subset cannot erode.
//!
//! What this does not check: whether a test in *another* repository exists.
//! Those rows name the test; that repository's own CI is where it is kept.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// The workflow groups issue #92 asks the matrix to cover. Every one must have
/// at least one row, `not-tested` or not.
const CATEGORIES: [&str; 13] = [
    "vm",
    "network",
    "volume",
    "snapshot",
    "backup-restore",
    "cold-migration",
    "live-migration",
    "rollout",
    "delete",
    "api-through-sentinel",
    "bgp-convergence",
    "tenant-isolation",
    "interrupted-connections",
];

const ACTORS: [&str; 2] = ["tenant", "admin"];
const KINDS: [&str; 2] = ["positive", "negative"];
const ENVIRONMENTS: [&str; 6] = [
    "unit",
    "integration",
    "nix-sandbox",
    "nix-vm",
    "lab",
    "hardware",
];
const COMPONENTS: [&str; 4] = ["cloud", "sentinel", "fabric", "wren"];

const NOT_TESTED: &str = "not-tested";
const LAB: &str = "lab (private)";
const NO_TEST: &str = "none";
/// The only hardware issue rows may point at: it owns the hardware evidence.
const HARDWARE_ISSUE: &str = "#3";
const FLAKE_CHECK: &str = "flake.nix#checks.x86_64-linux.";

/// Every key a row may carry, and whether it is a list. Anything else is a
/// typo, and a typo in `evidence` would read as a row without any.
const FIELDS: [(&str, Kind, Need); 13] = [
    ("id", Kind::Str, Need::Required),
    ("category", Kind::Str, Need::Required),
    ("workflow", Kind::Str, Need::Required),
    ("actor", Kind::Str, Need::Required),
    ("kind", Kind::Str, Need::Required),
    ("environment", Kind::Str, Need::Required),
    ("components", Kind::List, Need::Required),
    ("test_path", Kind::Str, Need::Required),
    ("evidence", Kind::Str, Need::Required),
    ("last_verified_shas", Kind::List, Need::Required),
    ("hardware", Kind::Str, Need::Optional),
    ("related", Kind::List, Need::Optional),
    ("notes", Kind::Str, Need::Optional),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Str,
    List,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Need {
    Required,
    Optional,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    Str(String),
    List(Vec<String>),
}

impl Value {
    fn kind(&self) -> Kind {
        match self {
            Value::Str(_) => Kind::Str,
            Value::List(_) => Kind::List,
        }
    }
}

#[derive(Debug, Default)]
struct Matrix {
    top: BTreeMap<String, Value>,
    rows: Vec<Row>,
}

#[derive(Debug)]
struct Row {
    line: usize,
    fields: BTreeMap<String, Value>,
}

impl Row {
    fn str(&self, key: &str) -> &str {
        match self.fields.get(key) {
            Some(Value::Str(s)) => s,
            _ => "",
        }
    }

    fn list(&self, key: &str) -> &[String] {
        match self.fields.get(key) {
            Some(Value::List(l)) => l,
            _ => &[],
        }
    }

    /// How a failure names the row: its id, and where it starts.
    fn at(&self) -> String {
        format!("row `{}` (matrix.toml line {})", self.str("id"), self.line)
    }
}

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn read(relative: &str) -> String {
    let path = repo().join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn matrix() -> Matrix {
    parse(&read("docs/acceptance/matrix.toml")).unwrap_or_else(|e| panic!("matrix.toml: {e}"))
}

/// Parse the subset of TOML the matrix is written in.
fn parse(text: &str) -> Result<Matrix, String> {
    let mut matrix = Matrix::default();
    for (index, raw) in text.lines().enumerate() {
        let n = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "[[row]]" {
            matrix.rows.push(Row {
                line: n,
                fields: BTreeMap::new(),
            });
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!(
                "line {n}: expected `key = value` or `[[row]]`: {raw}"
            ));
        };
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
            return Err(format!("line {n}: `{key}` is not a plain lowercase key"));
        }
        let value = parse_value(value.trim()).map_err(|e| format!("line {n}: {e}"))?;
        let fields = match matrix.rows.last_mut() {
            Some(row) => &mut row.fields,
            None => &mut matrix.top,
        };
        if fields.insert(key.to_string(), value).is_some() {
            return Err(format!("line {n}: `{key}` is given twice"));
        }
    }
    Ok(matrix)
}

fn parse_value(text: &str) -> Result<Value, String> {
    if text.starts_with('"') {
        let (s, rest) = parse_string(text)?;
        if !rest.trim().is_empty() {
            return Err(format!("unexpected text after a string: `{rest}`"));
        }
        return Ok(Value::Str(s));
    }
    if let Some(open) = text.strip_prefix('[') {
        let Some(inner) = open.strip_suffix(']') else {
            return Err("an array must close on the line it opens on".into());
        };
        let mut items = Vec::new();
        let mut rest = inner.trim();
        while !rest.is_empty() {
            let (item, after) = parse_string(rest)?;
            items.push(item);
            rest = after.trim_start();
            if let Some(next) = rest.strip_prefix(',') {
                rest = next.trim_start();
            } else if !rest.is_empty() {
                return Err(format!("expected `,` or `]` in an array, found `{rest}`"));
            }
        }
        return Ok(Value::List(items));
    }
    Err(format!(
        "only \"strings\" and [\"arrays\", \"of strings\"] are used in this file, found `{text}`"
    ))
}

/// A basic string at the start of `text`, and whatever follows it.
fn parse_string(text: &str) -> Result<(String, &str), String> {
    let Some(body) = text.strip_prefix('"') else {
        return Err(format!("expected a string, found `{text}`"));
    };
    let mut out = String::new();
    let mut chars = body.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Ok((out, &body[i + 1..])),
            '\\' => match chars.next() {
                Some((_, '"')) => out.push('"'),
                Some((_, '\\')) => out.push('\\'),
                other => return Err(format!("unsupported escape `\\{:?}`", other.map(|o| o.1))),
            },
            _ => out.push(c),
        }
    }
    Err(format!("unterminated string `{text}`"))
}

fn is_full_sha(s: &str) -> bool {
    s.len() == 40
        && s.chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// The repository a public CI run URL belongs to, if `evidence` is one.
fn ci_run_repo(evidence: &str) -> Option<&str> {
    let rest = evidence.strip_prefix("https://github.com/Velstra/")?;
    let (repo, run) = rest.split_once("/actions/runs/")?;
    let id = run.split_once("/job/").map_or(run, |(id, job)| {
        if job.is_empty() || !job.chars().all(|c| c.is_ascii_digit()) {
            ""
        } else {
            id
        }
    });
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) && COMPONENTS.contains(&repo))
        .then_some(repo)
}

#[test]
fn the_matrix_names_the_topology_it_was_written_for() {
    let matrix = matrix();
    let Some(Value::Str(version)) = matrix.top.get("topology_version") else {
        panic!("matrix.toml has no topology_version = \"...\" before its first row");
    };
    let topology = read("docs/acceptance/reference-topology.md");
    let stated = topology
        .lines()
        .find_map(|l| l.strip_prefix("Version: "))
        .expect("reference-topology.md has no `Version: ` line");
    assert_eq!(
        stated.trim(),
        version,
        "matrix.toml was written for topology version {version}, and the reference topology is \
         version {stated}. Re-check the lab and hardware rows, then move the version"
    );
    let unknown: Vec<&String> = matrix
        .top
        .keys()
        .filter(|k| k.as_str() != "topology_version")
        .collect();
    assert!(unknown.is_empty(), "unknown top-level keys: {unknown:?}");
}

#[test]
fn every_row_has_every_field_with_an_allowed_value() {
    let matrix = matrix();
    assert!(!matrix.rows.is_empty(), "the matrix has no rows");
    let mut ids = BTreeSet::new();
    for row in &matrix.rows {
        let at = row.at();
        for (key, value) in &row.fields {
            let Some((_, kind, _)) = FIELDS.iter().find(|field| field.0 == key.as_str()) else {
                panic!("{at}: unknown field `{key}`");
            };
            assert_eq!(value.kind(), *kind, "{at}: `{key}` has the wrong type");
        }
        for (key, _, need) in FIELDS {
            if need == Need::Required {
                assert!(row.fields.contains_key(key), "{at}: `{key}` is missing");
            }
        }
        for key in ["id", "workflow", "test_path", "evidence"] {
            assert!(!row.str(key).trim().is_empty(), "{at}: `{key}` is empty");
        }

        let id = row.str("id");
        assert!(
            id.split('-').all(|part| !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())),
            "{at}: an id is kebab-case"
        );
        assert!(ids.insert(id.to_string()), "{at}: the id is used twice");

        assert!(
            CATEGORIES.contains(&row.str("category")),
            "{at}: category must be one of {CATEGORIES:?}"
        );
        assert!(
            ACTORS.contains(&row.str("actor")),
            "{at}: actor must be one of {ACTORS:?}"
        );
        assert!(
            KINDS.contains(&row.str("kind")),
            "{at}: kind must be one of {KINDS:?}"
        );
        assert!(
            ENVIRONMENTS.contains(&row.str("environment")),
            "{at}: environment must be one of {ENVIRONMENTS:?}"
        );
        let components = row.list("components");
        assert!(!components.is_empty(), "{at}: no components");
        for c in components {
            assert!(
                COMPONENTS.contains(&c.as_str()),
                "{at}: component `{c}` must be one of {COMPONENTS:?}"
            );
        }
        for r in row.list("related") {
            let repo = r.split_once(':').map(|(repo, _)| repo).unwrap_or_default();
            assert!(
                COMPONENTS.contains(&repo),
                "{at}: a related test is `<repo>: <test>`, found `{r}`"
            );
        }
        if let Some(Value::Str(hardware)) = row.fields.get("hardware") {
            assert_eq!(
                hardware.as_str(),
                HARDWARE_ISSUE,
                "{at}: hardware evidence is owned by issue {HARDWARE_ISSUE}; link it, do not \
                 open a second backlog"
            );
        }
        if row.str("environment") == "hardware" {
            assert_eq!(
                row.str("hardware"),
                HARDWARE_ISSUE,
                "{at}: a hardware row links issue {HARDWARE_ISSUE}"
            );
        }
    }
}

/// `not-tested` is said, not implied: no row may read as tested by leaving
/// something out, and a row that says it was tested says where and at what.
#[test]
fn untested_rows_say_so_and_tested_rows_say_where() {
    for row in &matrix().rows {
        let at = row.at();
        let evidence = row.str("evidence");
        let shas = row.list("last_verified_shas");
        let environment = row.str("environment");
        if evidence == NOT_TESTED {
            assert!(
                shas.is_empty(),
                "{at}: a not-tested row was verified at nothing; leave last_verified_shas = []"
            );
            assert!(
                !row.str("notes").trim().is_empty(),
                "{at}: a not-tested row says why in `notes`"
            );
            continue;
        }
        if row.str("test_path") == NO_TEST {
            panic!("{at}: a row with no test cannot have evidence");
        }
        assert!(
            !shas.is_empty(),
            "{at}: evidence without the commits it ran at is not evidence"
        );
        let mut named = BTreeSet::new();
        for entry in shas {
            let Some((repo, sha)) = entry.split_once('=') else {
                panic!("{at}: `{entry}` is not `repo=<sha>`");
            };
            assert!(
                COMPONENTS.contains(&repo),
                "{at}: `{repo}` is not one of {COMPONENTS:?}"
            );
            assert!(is_full_sha(sha), "{at}: `{sha}` is not a full commit SHA");
            assert!(named.insert(repo), "{at}: `{repo}` is named twice");
        }
        if evidence == LAB {
            assert!(
                matches!(environment, "lab" | "hardware"),
                "{at}: `{LAB}` evidence comes from the lab or hardware environment"
            );
            continue;
        }
        let Some(repo) = ci_run_repo(evidence) else {
            panic!(
                "{at}: evidence is a public CI run (https://github.com/Velstra/<repo>/actions/runs/<id>), \
                 `{NOT_TESTED}` or `{LAB}`; found `{evidence}`"
            );
        };
        assert!(
            !matches!(environment, "lab" | "hardware"),
            "{at}: a lab or hardware run is `{LAB}`, never a public CI run"
        );
        assert!(
            named.contains(repo),
            "{at}: the run is in {repo}, so last_verified_shas names {repo}'s commit"
        );
    }
}

/// A Cloud test path names a file that exists, and a test in it that exists.
#[test]
fn every_cloud_test_path_exists() {
    let flake = read("flake.nix");
    for row in &matrix().rows {
        let at = row.at();
        let path = row.str("test_path");
        if path == NO_TEST {
            continue;
        }
        if let Some((repo, _)) = path.split_once(": ") {
            assert!(
                COMPONENTS.contains(&repo) && repo != "cloud",
                "{at}: another repository's test is `<repo>: <test>`, found `{path}`"
            );
            continue;
        }
        if let Some(check) = path.strip_prefix(FLAKE_CHECK) {
            assert!(
                flake
                    .lines()
                    .any(|l| l.trim_start().starts_with(&format!("{check} ="))),
                "{at}: flake.nix defines no check `{check}`"
            );
            continue;
        }
        let (file, test) = match path.split_once("::") {
            Some((file, test)) => (file, Some(test)),
            None => (path, None),
        };
        let full = repo().join(file);
        assert!(full.is_file(), "{at}: {file} does not exist");
        if let Some(test) = test {
            let source = std::fs::read_to_string(&full).unwrap();
            assert!(
                source.contains(&format!("fn {test}(")),
                "{at}: {file} has no `fn {test}`; was it renamed?"
            );
        }
    }
}

#[test]
fn every_workflow_the_issue_names_has_a_row() {
    let matrix = matrix();
    let present: BTreeSet<&str> = matrix.rows.iter().map(|r| r.str("category")).collect();
    let missing: Vec<&str> = CATEGORIES
        .iter()
        .copied()
        .filter(|c| !present.contains(c))
        .collect();
    assert!(missing.is_empty(), "no row for: {missing:?}");
    assert!(
        matrix
            .rows
            .iter()
            .any(|r| r.str("category") == "tenant-isolation" && r.str("kind") == "negative"),
        "tenant isolation needs negative rows: what must be refused"
    );
}

/// The page and the data name the same rows, so the summary a reader sees is
/// never a different matrix from the one that is linted.
#[test]
fn the_page_lists_exactly_the_rows_in_the_data() {
    let page = read("docs/acceptance/matrix.md");
    // Only the table under "## Rows"; the field table above it also starts
    // its lines with a backticked name.
    let listed: BTreeSet<String> = page
        .lines()
        .skip_while(|l| l.trim() != "## Rows")
        .filter_map(|l| l.strip_prefix("| `"))
        .filter_map(|l| l.split_once('`').map(|(id, _)| id.to_string()))
        .collect();
    let data: BTreeSet<String> = matrix()
        .rows
        .iter()
        .map(|r| r.str("id").to_string())
        .collect();
    let only_data: Vec<&String> = data.difference(&listed).collect();
    let only_page: Vec<&String> = listed.difference(&data).collect();
    assert!(
        only_data.is_empty() && only_page.is_empty(),
        "matrix.md and matrix.toml disagree. Only in matrix.toml: {only_data:?}. Only in \
         matrix.md: {only_page:?}"
    );
}

/// This repository is public. The lab behind `lab (private)` stays private:
/// no addresses and no provider names in any of the three files.
#[test]
fn nothing_private_is_written_down() {
    for file in [
        "docs/acceptance/matrix.toml",
        "docs/acceptance/matrix.md",
        "docs/acceptance/reference-topology.md",
    ] {
        let text = read(file);
        let lower = text.to_lowercase();
        for word in ["openstack", "hetzner", "proxmox"] {
            assert!(!lower.contains(word), "{file} names a provider (`{word}`)");
        }
        for token in text.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
            let parts: Vec<&str> = token.trim_matches('.').split('.').collect();
            let looks_like_v4 = parts.len() == 4
                && parts.iter().all(|p| {
                    !p.is_empty() && p.len() <= 3 && p.parse::<u16>().is_ok_and(|n| n <= 255)
                });
            assert!(!looks_like_v4, "{file} contains an address: {token}");
        }
    }
}

#[test]
fn the_parser_refuses_what_the_lint_could_not_read_correctly() {
    for (text, why) in [
        ("key = 1", "a bare number"),
        ("key = \"a\" # comment", "a trailing comment"),
        ("key = [\"a\",\n\"b\"]", "a multi-line array"),
        ("[row]", "a plain table"),
        ("Key = \"a\"", "an uppercase key"),
        ("key = \"a\"\nkey = \"b\"", "a repeated key"),
        (
            "key = \"a\\nb\"",
            "an escape other than quote and backslash",
        ),
    ] {
        assert!(parse(text).is_err(), "accepted {why}: {text:?}");
    }
    let parsed = parse(
        "top = \"t\"\n# comment\n\n[[row]]\nid = \"a-b\"\nlist = [\"x=1\", \"y\"]\nempty = []\n",
    )
    .expect("the subset parses");
    assert_eq!(parsed.top.get("top"), Some(&Value::Str("t".into())));
    assert_eq!(parsed.rows.len(), 1);
    assert_eq!(parsed.rows[0].line, 4);
    assert_eq!(
        parsed.rows[0].fields.get("list"),
        Some(&Value::List(vec!["x=1".into(), "y".into()]))
    );
    assert_eq!(
        parsed.rows[0].fields.get("empty"),
        Some(&Value::List(Vec::new()))
    );
}

#[test]
fn only_a_velstra_actions_run_counts_as_a_ci_run() {
    assert_eq!(
        ci_run_repo("https://github.com/Velstra/cloud/actions/runs/123"),
        Some("cloud")
    );
    assert_eq!(
        ci_run_repo("https://github.com/Velstra/sentinel/actions/runs/1/job/2"),
        Some("sentinel")
    );
    for not in [
        "https://github.com/Velstra/cloud/actions/runs/",
        "https://github.com/Velstra/cloud/actions/runs/12x",
        "https://github.com/Velstra/cloud/actions/runs/1/job/",
        "https://github.com/Velstra/other/actions/runs/1",
        "https://example.com/Velstra/cloud/actions/runs/1",
        "lab (private)",
    ] {
        assert_eq!(ci_run_repo(not), None, "{not}");
    }
}
