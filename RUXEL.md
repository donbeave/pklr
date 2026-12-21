# Branch `ruxel/v7.0.1`

jdx/pklr release v7.0.1 plus the changes below, for tailrocks/ruxel. The
branch goes away when an upstream release has them.

## Carried changes

1. `Evaluator::eval_file_json_blocking` is public. A host with its own
   `EvalCapabilities` has no other way to get the JSON that
   `pkl eval -f json` renders, because `output` of an imported module cannot
   be read.
2. `new` on a union type alias without a `*` default is refused, as Pkl
   refuses it.

3. Fixes for faults of v7.0.1 that Apple pkl 0.33.1 does not have. Each is its
   own commit with a case under `tests/apple/cases/`, compared with the output
   of Apple pkl 0.33.1 by `tests/apple_compare.rs`:
   - a `local` of a base module or object is bound again to the amender's
     values (`LocalBinding::Late`);
   - a type constraint of an inherited property is checked on an override, and
     a constraint is read in the scope where it was written, for aliases and
     for class properties;
   - a class method is found inside a lambda in a property; an amended
     property that reads the module's own import is bound through an import;
   - a class keeps its parent from an imported module; a `local function` can
     call itself; an untyped `new` argument takes its parameter's type;
   - evaluation speed: one large-stack run instead of two, Int indexing of a
     list without a storage key, a lambda call shares the caller's `this`.

## Partial modules (round 10)

The premise: pklr evaluates a module partially as an optimization, and a partial module must never be visible in a result.

1. Narrowed: an import read for some members (`eval_file_with_requested_fields`, `src/eval/loading.rs`); its `module`/`this` holds only those members, and `function get() = module` or `self = module` hands that view out (`gap16_p_*`, `gap16_f1_untyped_get`).
2. In flight: the value `module`/`this` while its module is still evaluated (`module_snapshot`, `src/eval/module.rs`; the main module at depth 0 has no entries at all), and the empty placeholder of an import in a cycle (`src/eval/loading.rs`, `Value::Object(Arc::default(), None)`); amended, it skipped every declared type (`gap16_o3_*`, `gap16_f1_inflight_helper`).
3. Cut by a cycle: a module that inherits a module still being evaluated keeps no entries (`inherits_unfinished_module`), and was cached as if whole (`gap16_f1_cache_poison`).
4. Merged: two narrowed imports of one module saved two partial scopes, and `ModuleScopeSnapshot::merged_over` (`src/eval.rs`) joined them, replacing the larger with the smaller (`gap16_f6_*`).
5. Each path reached the result through an amendment that merged the evaluated members unchecked (`eval_value_amendment`, `eval_amended_object`, `src/eval/amend.rs`) or through a member read or render of the view that lacked members.

## Known faults that are not fixed here

Each has a case directory under `tests/apple/cases/` that is not listed in
`tests/apple_compare.rs`; `reviews/result.md` of the ChainArgos pklr area
describes them.

- `gap03_*`: an amended module whose base reads a member the amender
  overrides through `super`, a local or a method of the same name.
- `gap02_lambda_before_method`, `gap07_mutual`, `gap08_type_any`: a lambda
  that calls a method of its class before the property; mutually recursive
  local functions; `Any` as a parameter type.
- `gap01_module_member_in_amended_object`, `gap01_typed_object_local`.
- `gap15_r13_alias`: the same three-module chain where the last module
  declares `local typealias C = Int` for the class `C` its base's member is
  declared with: the member is built as the alias (`Cannot instantiate ... Int`).
  The class name is read in the amending module, where the alias hides it.
  Apple pkl reads it where the class was declared. A shadowing `local` value
  or class is fixed (cases `gap15_r13_shadow`, `_local_class`, `_listing`).
- `gap15_r21_let_call`: a call `f(..)` names a function, never a value, in
  Apple pkl. pklr keeps functions and values in one namespace. A parameter
  named like the function is told apart (the function is called), but a
  `let` variable or a nested `local` that holds a lambda and is named like
  the function still takes the call.
- `(module) { ... }` and `(this) { ... }` in the module that is being
  evaluated (the main module, or an imported one amending its own `module`)
  skip the constraints of its typed members. A module value that an importer
  reads (`lib.me`) is loaded whole when amended, so its constraints hold.
- `gap13_s2_self_listing_amended`: an imported module's member that reads
  itself (a Listing `x = new Listing { k; x[0] + 1 }`, a Mapping, a body
  `x { a = k; b = x.a + 1 }`, a member that reads such a member) keeps its
  own evaluated elements when the amender changes `k`.
- Cases recorded in earlier rounds but never run by `tests/apple_compare.rs`
  until round 10, which now refuses an unlisted case directory: an amended
  module read through an importer loses inherited members
  (`gap03_super_read`, `gap03_super_amend`, `gap03_extends_method`,
  `gap03_local_not_override`, `gap03_two_levels_override`); a body local
  reading a nested child (`gap01_nested_local_reads_child`, `_plain`); a
  lambda or a function read before its declaration (`gap02_lambda_before_method`,
  `gap07_mutual`); `new Any {}` is accepted (`gap08_type_any`).
- `gap13_s2_chain_forward`: a chain of modules that amend one another's
  hidden members, where the member reads a `local` that reads a member
  declared later in its module, is still exponential in the chain's depth
  (16 levels: 21 s; Apple pkl is instant). The same chain with that member
  declared first is fast.
- `gap13_s2_chain_constrained`: the same chain with a constrained type on the
  amended member (`hidden x: m0(v >= 0) = (m0) {}`), and members read through
  `this`, `module` or a method, are evaluated again for every amendment.

Reported upstream: https://github.com/jdx/pklr/issues/570 (the `local` fault).
