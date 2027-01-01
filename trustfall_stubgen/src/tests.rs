use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
};

use super::generate_rust_stub;

/// Write the given contents to a file, asserting that the file did not previously exist.
fn write_new_file(path: &Path, contents: &str) {
    match path.try_exists() {
        Ok(true) => panic!("file at path unexpectedly already exists: {}", path.display()),
        Ok(false) => std::fs::write(path, contents).expect("failed to write file"),
        Err(e) => panic!("{e}"),
    }
}

fn assert_generated_code_compiles(path: &Path) {
    let output = std::process::Command::new(env!("CARGO"))
        .arg("locate-project")
        .arg("--workspace")
        .arg("--message-format=plain")
        .output()
        .expect("error running `cargo locate-project`")
        .stdout;
    let workspace_cargo_toml_path =
        Path::new(std::str::from_utf8(&output).expect("not legal utf-8").trim());

    let trustfall_lib_path =
        workspace_cargo_toml_path.parent().expect("no parent path").join("trustfall");

    let trustfall_lib_str = trustfall_lib_path.display();

    // On Windows, paths are written with unescaped backslashes. Using single
    // quotes forces literal interpretation of the string, preventing errors
    // due to invalid escape sequences.
    let cargo_toml = format!(
        "
[package]
name = \"tests\"
publish = false
version = \"0.1.0\"
edition = \"2021\"
rust-version = \"1.70\"

[dependencies]
trustfall = {{ path = '{trustfall_lib_str}' }}

[workspace]
"
    );
    let mut cargo_toml_path = PathBuf::from(path);
    cargo_toml_path.push("Cargo.toml");
    write_new_file(cargo_toml_path.as_path(), &cargo_toml);

    // The stubs have unfinished bodies, and this wrapper doesn't use their full API.
    // Allow the resulting unused-code lints so CI can deny all other warnings.
    let lib_rs = "\
#[allow(dead_code, unused_imports, unused_variables)]
mod adapter;
";
    let mut lib_rs_path = PathBuf::from(path);
    lib_rs_path.push("src");
    lib_rs_path.push("lib.rs");
    write_new_file(lib_rs_path.as_path(), lib_rs);

    // Run `cargo test --no-run` over the generated code.
    // This is like a `cargo check` but includes `#[cfg(test)]` code as well.
    let output = Command::new("cargo")
        .current_dir(path)
        .arg("test")
        .arg("--no-run")
        .output()
        .expect("failed to execute process");

    assert!(
        output.status.success(),
        "stdout:\n{}\n\nstderr:\n{}",
        std::str::from_utf8(&output.stdout).expect("invalid utf-8"),
        std::str::from_utf8(&output.stderr).expect("invalid utf-8"),
    );

    // Clean up the new files we created, so as not to confuse the remaining tests.
    std::fs::remove_file(cargo_toml_path).expect("failed to remove Cargo.toml file");
    std::fs::remove_file(lib_rs_path).expect("failed to remove lib.rs file");

    // Clean up the "target" directory so we don't
    // have to worry about traversing those files in the rest of the tests.
    // This is just an optimization, we don't really care if it succeeds.
    let mut target = PathBuf::from(path);
    target.push("target");
    let _ = std::fs::remove_dir_all(&target);
}

fn get_relevant_files_from_dir(path: &Path) -> BTreeMap<PathBuf, PathBuf> {
    let curdir = format!(".{}", std::path::MAIN_SEPARATOR_STR);
    let mut base = path.to_str().expect("failed to make input path");
    base = base.strip_prefix(curdir.as_str()).unwrap_or(base);
    let base = format!("{base}{}", std::path::MAIN_SEPARATOR_STR);

    let mut dir_glob = path.to_path_buf();
    dir_glob.push("**");
    dir_glob.push("*");

    glob::glob(dir_glob.to_str().expect("failed to convert path to &str"))
        .expect("failed to list dir")
        .filter_map(|res| {
            let pathbuf = res.expect("failed to check file");
            if !pathbuf.is_file() {
                return None;
            }

            let extension = pathbuf.extension().and_then(|x| x.to_str()).unwrap_or_default();
            if matches!(extension, "rs" | "graphql") {
                let mut matched_filepath = pathbuf.to_str().expect("failed to make str");
                matched_filepath =
                    matched_filepath.strip_prefix(curdir.as_str()).unwrap_or(matched_filepath);
                let key = matched_filepath
                    .strip_prefix(&base)
                    .expect("base path was not present as prefix");
                Some((Path::new(key).to_path_buf(), pathbuf))
            } else {
                None
            }
        })
        .collect()
}

fn assert_generated_code_is_unchanged(test_dir: &Path, expected_dir: &Path) {
    let test_files = get_relevant_files_from_dir(test_dir);
    let expected_files = get_relevant_files_from_dir(expected_dir);

    assert!(!test_files.is_empty());
    assert!(!expected_files.is_empty());

    let mut unexpected_files = test_files.clone();
    unexpected_files.retain(|k, _| !expected_files.contains_key(k));

    let mut missing_expected_files = expected_files.clone();
    missing_expected_files.retain(|k, _| !test_files.contains_key(k));

    for key in test_files.keys().filter(|k| expected_files.contains_key(*k)) {
        let expected_filepath = &expected_files[key];
        let test_filepath = &test_files[key];
        println!("{expected_filepath:?} {test_filepath:?}");

        let expected = std::fs::read_to_string(expected_filepath).expect("failed to read file");
        let actual = std::fs::read_to_string(test_filepath).expect("failed to read file");

        similar_asserts::assert_eq!(expected, actual);
    }

    assert!(unexpected_files.is_empty(), "unexpected files found: {unexpected_files:?}");
    assert!(
        missing_expected_files.is_empty(),
        "expected files were missing: {missing_expected_files:?}"
    );
}

fn test_schema(name: &str) {
    let test_dir = std::env::temp_dir().join("trustfall_stubgen").join("tests").join(name);
    let _ = std::fs::remove_dir_all(&test_dir); // it's fine if the dir didn't exist

    let curdir = PathBuf::from(format!(".{}", std::path::MAIN_SEPARATOR_STR));

    let schema_path = curdir.clone().join("test_data").join(format!("{name}.graphql"));
    let schema = std::fs::read_to_string(&schema_path).expect("failed to read schema file");

    let test_src_dir = test_dir.clone().join("src");
    generate_rust_stub(&schema, &test_src_dir).expect("failed to generate stub");

    let expected_dir = curdir.clone().join("test_data").join("expected_outputs").join(name);
    assert_generated_code_compiles(&test_dir);
    assert_generated_code_is_unchanged(&test_src_dir, &expected_dir);
}

#[test]
fn readme_example_schema() {
    let readme = std::fs::read_to_string("README.md").expect("failed to read README.md");
    let schema = std::fs::read_to_string("test_data/readme_example.graphql")
        .expect("failed to read schema file");
    assert!(
        readme.contains(&format!("```graphql\n{schema}```")),
        "the README example doesn't match test_data/readme_example.graphql"
    );

    test_schema("readme_example")
}

#[test]
fn hackernews_schema() {
    test_schema("hackernews")
}

#[test]
fn use_reserved_rust_names_in_schema() {
    test_schema("use_reserved_rust_names_in_schema");
}

#[test]
fn no_edges_schema() {
    test_schema("no_edges")
}

#[test]
#[should_panic(
    expected = "cannot generate adapter for a schema containing both 'Type' and 'Type_' vertices, consider renaming one of them"
)]
fn use_type_and_typeunderscore_edge_names() {
    test_schema("use_type_and_typeunderscore_edge_names");
}

#[test]
#[should_panic(
    expected = "cannot generate adapter for a schema containing both 'Type_' and 'Type' as field names on vertex 'Type', consider renaming one of them"
)]
fn vertextype_with_type_and_typeunderscore_edge_and_property() {
    test_schema("vertextype_with_type_and_typeunderscore_edge_and_property");
}

#[test]
#[should_panic(
    expected = "cannot generate adapter for a schema containing both 'Type' and 'Type_' as field names on vertex 'Type', consider renaming one of them"
)]
fn vertextype_with_type_and_typeunderscore_edges() {
    test_schema("vertextype_with_type_and_typeunderscore_edges");
}

#[test]
#[should_panic(
    expected = "cannot generate adapter for a schema containing both 'Type' and 'Type_' as field names on vertex 'Type', consider renaming one of them"
)]
fn vertextype_with_type_and_typeunderscore_properties() {
    test_schema("vertextype_with_type_and_typeunderscore_properties");
}
