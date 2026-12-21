//! pklr against Apple's pkl on reduced cases.
//!
//! Each directory under `tests/apple/cases` holds a `main.pkl` and the output
//! the pinned `pkl` CLI gave for it, written by `scripts/apple-expected.sh`,
//! never by hand: `expected.json` when pkl evaluates the module, and
//! `expected.error` (pkl's first error line) when it refuses it. pklr must give
//! the same JSON, or refuse the module. Its message is not compared: the
//! wording is pklr's own.

#![cfg(feature = "native-io")]

use std::path::PathBuf;

fn run(case: &str) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/apple/cases")
        .join(case);
    let result = pklr::eval_to_json(&dir.join("main.pkl"));
    if let Ok(json) = std::fs::read_to_string(dir.join("expected.json")) {
        let expected: serde_json::Value = serde_json::from_str(&json).unwrap();
        match result {
            Ok(actual) => assert_eq!(actual, expected, "pkl and pklr differ on {case}"),
            Err(error) => panic!("pkl evaluates {case}, pklr fails: {error}"),
        }
    } else {
        let expected = std::fs::read_to_string(dir.join("expected.error"))
            .unwrap_or_else(|_| panic!("{case} has neither expected.json nor expected.error"));
        if let Ok(actual) = result {
            panic!(
                "pkl refuses {case} ({}), pklr evaluates it to {actual}",
                expected.trim()
            );
        }
    }
}

macro_rules! cases {
    ($($name:ident),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                run(stringify!($name));
            }
        )*
    };
}

cases!(
    gap01_body_local_redeclared,
    gap01_child_local_public,
    gap01_class_local_public,
    gap01_class_local_redeclared,
    gap01_late_alias,
    gap01_late_alias_is,
    gap01_late_alias_violated,
    gap01_late_body_local,
    gap01_late_in_lambda,
    gap01_late_local_class,
    gap01_late_mixin,
    gap01_late_module_field,
    gap01_late_unamended_member,
    gap01_local_function,
    gap01_local_property,
    gap01_no_default,
    gap01_overlay_local_public,
    gap01_overlay_local_redeclared,
    gap01_three_levels,
    gap02_instance_override,
    gap02_method_chain,
    gap02_method_chained,
    gap02_method_in_lambda,
    gap02_method_not_hidden,
    gap02_method_overridden,
    gap02_method_shadowed,
    gap02_method_this_chained,
    gap02_method_this_read,
    gap03_alias_shadowed,
    gap03_amended_import,
    gap03_base_alias,
    gap03_body_amendment,
    gap03_extends_type_only,
    gap03_import_in_lambda,
    gap03_local_function_shadow,
    gap03_nested_object,
    gap03_overridden_import,
    gap03_overridden_missing,
    gap03_overridden_syntax,
    gap03_two_levels,
    gap06_parent_grandparent,
    gap06_parent_import,
    gap06_parent_is_check,
    gap06_parent_local_class,
    gap06_parent_method,
    gap06_parent_override,
    gap06_parent_two_imports,
    gap07_amended,
    gap07_amended_shadowed_local,
    gap07_closure_apply,
    gap07_deep,
    gap07_failed_read,
    gap07_in_class,
    gap07_in_lambda,
    gap07_in_listing,
    gap07_in_object,
    gap07_interpolation,
    gap07_local_recursion,
    gap07_nested_local,
    gap07_param_same_name,
    gap07_shadow_param,
    gap07_this_member,
    gap07_typealias_class,
    gap07_typealias_rebind,
    gap07_untyped_param,
    gap08_alias_same_name,
    gap08_anon_new_alias,
    gap08_anon_new_arg,
    gap08_anon_new_class,
    gap08_anon_new_dynamic,
    gap08_anon_new_explicit_dynamic,
    gap08_anon_new_if,
    gap08_anon_new_lambda,
    gap08_anon_new_local_function,
    gap08_anon_new_mapping,
    gap08_anon_new_method,
    gap08_anon_new_nested_call,
    gap08_anon_new_nullable,
    gap08_anon_new_property,
    gap08_anon_new_second,
    gap08_anon_new_union,
    gap08_constrained_base,
    gap08_generic_base,
    gap08_imported_class,
    gap08_imported_method_class,
    gap08_imported_same_class,
    gap08_qualified_class,
    gap08_type_map,
    gap08_type_object,
    gap08_type_parameter_refused,
    gap08_type_unknown,
    gap10_amend_object,
    gap10_child_alias_ok,
    gap10_child_declares_alias,
    gap10_child_local_shadows,
    gap10_class_override,
    gap10_constraint_override,
    gap10_extends_module,
    gap10_import_constraint,
    gap10_lambda_helper,
    gap10_listing_element,
    gap10_middle_fixed,
    gap10_nullable_null,
    gap10_override_alias,
    gap10_override_within,
    gap10_reads_overridden,
    gap10_string_constraint,
    gap10_two_levels,
    gap10_union_other,
    gap11_amender_builtin,
    gap11_amender_builtin_is,
    gap11_amender_function,
    gap11_amender_function_is,
    gap11_amender_import,
    gap11_amender_import_is,
    gap11_amender_ok,
    gap11_amends_param,
    gap11_amends_param_refused,
    gap11_class_chain,
    gap11_class_chain_ok,
    gap11_class_constraint,
    gap11_class_late_helper,
    gap11_class_local_ok,
    gap11_class_local_shadow,
    gap11_class_local_value,
    gap11_class_property,
    gap11_dotdot_path,
    gap11_for_generator,
    gap11_function_shadows,
    gap11_function_shadows_ok,
    gap11_generic_class_arg,
    gap11_generic_class_arg_refused,
    gap11_generic_nested,
    gap11_generic_nested_list,
    gap11_generic_nested_list_refused,
    gap11_generic_nested_refused,
    gap11_generic_shadows,
    gap11_generic_site_alias,
    gap11_generic_site_alias_refused,
    gap11_import_shadows,
    gap11_import_shadows_module,
    gap11_lambda_constraint,
    gap11_length_binding,
    gap11_method_shadows,
    gap11_module_amend_shadow,
    gap11_outer_site,
    gap11_sub_alias,
    gap11_sub_body_local,
    gap11_sub_chain,
    gap11_sub_class_local,
    gap11_sub_function,
    gap11_sub_local,
    gap11_sub_member_override,
    gap11_sub_override,
    gap11_sub_retyped,
    gap11_sub_value_local,
    gap11_text_ext_bare,
    gap11_text_ext_is_bare,
    gap11_text_ext_is_text,
    gap11_text_ext_text,
    gap11_text_nested_list,
    gap11_text_nested_list_is,
    gap11_text_nested_list_site,
    gap11_text_nested_listing,
    gap11_text_nested_listing_is_bare,
    gap11_text_nested_listing_site,
    gap11_text_nested_mapping,
    gap11_text_nested_mapping_is_bare,
    gap11_text_nested_mapping_site,
    gap11_text_nested_nullable,
    gap11_text_nested_nullable_is,
    gap11_text_nested_nullable_site,
    gap11_text_nested_ok,
    gap11_text_own_class,
);
