//! `new` on a union type alias, as Pkl answers it.

#![cfg(feature = "native-io")]

fn eval(source: &str) -> Result<pklr::Value, pklr::Error> {
    pklr::Evaluator::new().eval_source(source, std::path::Path::new("/tmp/union_alias_new.pkl"))
}

#[test]
fn a_union_alias_without_a_default_cannot_be_instantiated() {
    let error = eval("class A\nclass B\ntypealias C = A|B\nvalue = new C {}\n")
        .expect_err("Pkl refuses it");
    assert!(
        error.to_string().contains("Cannot instantiate type `C`."),
        "{error}"
    );
}

#[test]
fn a_union_alias_with_a_default_instantiates_it() {
    eval("typealias C = *Listing<String>|Dynamic\nvalue = new C { \"a\" }\n").expect("the default");
}
