//! A typed member of an amended import that fails its check names the
//! property, as it does when the module is not amended.

#![cfg(feature = "native-io")]

#[test]
fn a_failed_type_check_names_the_property_of_an_amended_import() {
    let dir =
        std::env::temp_dir().join(format!("pklr-amended-import-error-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("lib.pkl"),
        "a = 1\nb: Int = if (a > 3) \"str\" else a\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.pkl"),
        "import \"lib.pkl\"\nr = (lib) { a = 5 }\n",
    )
    .unwrap();
    let result = pklr::eval_to_json(&dir.join("main.pkl"));
    let _ = std::fs::remove_dir_all(&dir);
    let message = result.unwrap_err().to_string();
    assert!(
        message.contains("Expected value of type `Int`, but got type `String`"),
        "{message}"
    );
    assert!(message.contains("in property 'b'"), "{message}");
}

#[test]
fn a_thrown_error_of_a_typed_member_names_no_property() {
    let dir =
        std::env::temp_dir().join(format!("pklr-amended-import-throw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("lib.pkl"),
        "a = 1\nb: Int = if (a > 3) throw(\"boom\") else a\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.pkl"),
        "import \"lib.pkl\"\nr = (lib) { a = 5 }\n",
    )
    .unwrap();
    let result = pklr::eval_to_json(&dir.join("main.pkl"));
    let _ = std::fs::remove_dir_all(&dir);
    let message = result.unwrap_err().to_string();
    assert!(message.contains("boom"), "{message}");
    assert!(!message.contains("in property"), "{message}");
}
