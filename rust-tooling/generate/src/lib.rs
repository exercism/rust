use std::{
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

use anyhow::{Context, Result};
use tera::Tera;

use models::{
    exercise_config::get_excluded_tests,
    problem_spec::{TestCase, get_additional_test_cases, get_canonical_data},
};
use tera_contrib::{json::json_encode, regex::Matching};

use crate::custom_filters::{fmt_num, make_ident, to_hex};

mod custom_filters;

pub struct GeneratedExercise {
    pub gitignore: String,
    pub manifest: String,
    pub lib_rs: String,
    pub example: String,
    pub test_template: String,
    pub tests: String,
}

pub fn new(slug: &str) -> GeneratedExercise {
    let crate_name = slug.replace('-', "_");

    let tests = generate_tests(slug).unwrap_or_else(|e| {
        eprintln!("WARNING: Failed to generate tests:\n{e:?}");
        FALLBACK_TESTS.into()
    });

    GeneratedExercise {
        gitignore: GITIGNORE.into(),
        manifest: generate_manifest(&crate_name),
        lib_rs: LIB_RS.into(),
        example: EXAMPLE_RS.into(),
        test_template: TEST_TEMPLATE.into(),
        tests,
    }
}

static GITIGNORE: &str = "\
/target
Cargo.lock
";

fn generate_manifest(crate_name: &str) -> String {
    format!(
        "\
[package]
name = \"{crate_name}\"
version = \"0.1.0\"
edition = \"2024\"

# Not all libraries from crates.io are available in Exercism's test runner.
# The full list of available libraries is here:
# https://github.com/exercism/rust-test-runner/blob/main/local-registry/Cargo.toml
[dependencies]
"
    )
}

static LIB_RS: &str = "\
pub fn TODO(input: TODO) -> TODO {
    todo!(\"use {input} to solve the exercise\")
}
";

static EXAMPLE_RS: &str = "\
pub fn TODO(input: TODO) -> TODO {
    TODO
}
";

static TEST_TEMPLATE: &str = include_str!("../templates/default_test_template.tera");

static FALLBACK_TESTS: &str = "\
#[test]
fn invalid_template() {
    panic!(\"The exercise generator failed to produce valid tests from the template. Fix `.meta/test_template.tera`. To write tests manually you MUST delete the template.\");
}
";

fn remove_excluded_tests(cases: &mut Vec<TestCase>, excluded_tests: &[String]) {
    cases.retain(|case| match case {
        TestCase::Single { case } => !excluded_tests.contains(&case.uuid),
        _ => true,
    });
    for case in cases {
        if let TestCase::Group { cases, .. } = case {
            remove_excluded_tests(cases, excluded_tests)
        }
    }
}

fn generate_tests(slug: &str) -> Result<String> {
    let mut cases = {
        let mut cases = get_canonical_data(slug)
            .map(|data| data.cases)
            .unwrap_or_default();
        cases.extend_from_slice(&get_additional_test_cases(slug));
        cases
    };
    let excluded_tests = get_excluded_tests(slug);
    let mut template = Tera::new();

    // register custom filters (before adding template file)
    template.register_filter("json_encode", json_encode);
    template.register_test("matching", Matching::default());
    template.register_filter("to_hex", to_hex);
    template.register_filter("make_ident", make_ident);
    template.register_filter("fmt_num", fmt_num);

    let template_path = PathBuf::from(format!(
        "exercises/practice/{slug}/.meta/test_template.tera"
    ));
    if template_path.exists() {
        template.add_template_file(template_path, Some("test_template.tera"))?;
    } else {
        template
            .add_raw_template("test_template.tera", TEST_TEMPLATE)
            .context("failed to add default template")?;
    }

    remove_excluded_tests(&mut cases, &excluded_tests);

    let cases = serde_json::to_value(&cases).context("failed to convert test cases to JSON")?;
    let mut context = tera::Context::new();
    context.insert_value("cases", json_to_tera(cases)?);

    let rendered = template
        .render("test_template.tera", &context)
        .with_context(|| format!("failed to render template of '{slug}'"))?;

    // Remove ignore-annotation on first test.
    // This could be done in the template itself,
    // but doing it here makes all templates more readable.
    // Also, it is harder to do this in the template when the template
    // generates test functions inside a macro for modules.
    let rendered = rendered.replacen("#[ignore]\n", "", 1);

    let mut child = Command::new("rustfmt")
        .args(["--color=always", "--edition=2024"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn rustfmt process")?;

    child
        .stdin
        .as_mut()
        .context("failed to get rustfmt's stdin")?
        .write_all(rendered.as_bytes())
        .context("failed to write to rustfmt's stdin")?;
    let rustfmt_out = child
        .wait_with_output()
        .context("failed to get rustfmt's output")?;

    if !rustfmt_out.status.success() {
        let rustfmt_error = String::from_utf8_lossy(&rustfmt_out.stderr);
        let mut last_16_error_lines = rustfmt_error.lines().rev().take(16).collect::<Vec<_>>();
        last_16_error_lines.reverse();
        let last_16_error_lines = last_16_error_lines.join("\n");

        eprintln!(
            "{last_16_error_lines}\
^ last 16 lines of errors from rustfmt
Check the test template (.meta/test_template.tera)
It probably generates invalid Rust code."
        );

        // still return the unformatted content to be written to the file
        return Ok(rendered);
    }
    Ok(String::from_utf8_lossy(&rustfmt_out.stdout).into_owned())
}

/// Converts a `serde_json::Value` into a `tera::Value`.
///
/// We cannot simply pass our data to `tera::Context::insert`, because
/// that goes through tera's own serde serializer. serde_json's feature
/// `arbitrary_precision` serializes numbers as a struct, which tera turns into
/// a map like `{"$serde_json::private::Number": "42"}`.
///
/// This used to just work with tera v1, because it used `serde_json::Value`
/// internally. But upstream doesn't want to support it in v2 anymore:
/// <https://github.com/Keats/tera/pull/1060>
fn json_to_tera(value: serde_json::Value) -> Result<tera::Value> {
    use serde_json::Value as Json;

    Ok(match value {
        Json::Null => tera::Value::none(),
        Json::Bool(b) => b.into(),
        Json::Number(n) => {
            if let Some(n) = n.as_u64() {
                n.into()
            } else if let Some(n) = n.as_i64() {
                n.into()
            } else if let Some(n) = n.as_u128() {
                n.into()
            } else if let Some(n) = n.as_i128() {
                n.into()
            } else if let Some(n_f64) = n.as_f64() {
                // This is a precaution in case problem-specifications adds a
                // test with a number that doesn't losslessly fit into one of
                // Rust's built-in number types. It can technically produce
                // false positives, but fixing that prematurely isn't worth it.
                anyhow::ensure!(
                    format!("{n_f64:?}") == n.as_str(),
                    "representing {n} as f64 might lose precision"
                );
                n_f64.into()
            } else {
                anyhow::bail!("number does not fit into f64: {n}");
            }
        }
        Json::String(s) => s.into(),
        Json::Array(array) => array
            .into_iter()
            .map(json_to_tera)
            .collect::<Result<Vec<_>>>()?
            .into(),
        Json::Object(object) => object
            .into_iter()
            .map(|(k, v)| Ok((tera::value::Key::from(k), json_to_tera(v)?)))
            .collect::<Result<tera::Map>>()?
            .into(),
    })
}
