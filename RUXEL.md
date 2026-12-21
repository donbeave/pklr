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

Each path reached a result in round 9. Round 10 gives them one place:

- `whole_module` (`src/eval/loading.rs`) is the one place a partial module
  value becomes whole: amending a narrowed import, or an import cut short by
  a cycle, and reading a member that its view lacks, evaluate the import whole
  through `eval_import_file`. An import used as a whole object (`toMap`,
  `toDynamic`, `getProperty`, `hasProperty`, ..., passed to a function) is
  never narrowed (`is_intrinsic_object_method`, `src/eval/analysis.rs`). A
  module still being evaluated cannot be made whole: amending it fails with
  "Cannot amend module ... while it is being evaluated", a real cycle error,
  never an unchecked merge.
- A module amended while it is evaluated (`(module) { }` in its own body, or
  an import in a cycle) is rebuilt from what it declares
  (`open_module_declarations`): its typed members are checked, its methods
  and locals are bound, and a local that is not settled yet is a deferred
  "Circular reference" failure. Its members are composed by the function
  that composes them for a module amending it (`compose_module_members`,
  `src/eval/module.rs`): an inherited member keeps the body that amends it,
  and an own member, one written as a body too, reads the module's `local`s
  as the amended module has them.
- An amendment may add only members its base declares
  (`check_new_members`/`check_amendment_body`, `src/eval/amend.rs`), the same
  rule for properties, generators and spreads, for a module and for a class
  instance. A module value carries a `ModuleIdentity`: its name, its class
  (that of the module it amends, if it amends one), which `getClass()`
  returns, and the module itself, which `reflect.Module` describes; an
  imported, amended or in-flight module value says the same. `module` and
  `this` of a module always carry its source, so no code tells a module by a
  binding name or by a missing source.
- A constraint reads a module `local` as the amended receiver sees it: the
  local is evaluated in the receiver's scope and `this` is the checked value
  only inside the constraint itself (`Expr::TemplateLocals`, also carried
  into a constraint inside a type argument such as `Listing<Int(this < b)>`).
- Names: a call `f(..)` looks among methods only; one rule
  (`types::new_of_type`) reads a declared type where it was declared.
  Whole-object methods are decided by the value's kind: a module is not a
  `Dynamic` (`ObjectSource::is_dynamic`), so it has no `toList` and
  `containsKey`.

Removed: `reload_module_whole` and its cache `reloaded_modules`,
`ModuleScopeSnapshot::merged_over`, `self_under_param`/`get_beside`,
`with_type_names`, `scope_for_expected_type`, the `inherited_names` return,
the module without a source, `poison_module_arguments` with
`module_arg_members`/`module_arg_used`, the four open-class member checks and
`validate_new_object_body` (now `check_new_members`), `module_for_type_check`,
the `getClass`/`reflect` paths that recognised a module by its binding
name, and `module_with_class`/`module_binding_source`, which kept a module's
class only on its `module` binding. `with_type_locals`/`shadow_type_reads` stay: they carry a module's late
locals into a constraint, now also into the text of a constrained base type.

## Conformance gate

CI job `conformance` (`.github/workflows/ci.yml`) runs Apple's language snippet
tests (`pkl-core/src/test/files/LanguageSnippetTests/input` of apple/pkl) with
`scripts/conformance.py --gate scripts/conformance-baseline.json`.

- The corpus is apple/pkl at the tag of the pkl that `mise.toml` pins (0.33.1,
  commit 98b6f96b697292a9aadfb7632e1892efa838a12b). It is fetched on each run
  and not kept in this repository. The gate refuses a corpus at another commit
  or a pkl of another version than the baseline names.
- Licence: apple/pkl is Apache-2.0 (`LICENSE.txt`, `NOTICE.txt`). The licence
  allows running the files in CI. It also allows keeping a copy, if the copy
  carries LICENSE and NOTICE and marks changed files. A copy is not needed, so
  none is kept.
- The expected result of each file is what Apple pkl gives on the same runner.
  pklr never supplies an expected result.
- A file passes when pklr renders pkl's JSON (or text), or refuses what pkl
  refuses. The gate fails when a file that passed in the baseline does not pass
  now, for any reason: another result, a skip or a missing file.
- A fix may raise the count, never lower it. Raising the baseline
  (`--save scripts/conformance-baseline.json`) is a commit of its own.

## Known faults that are not fixed here

Each has a case directory under `tests/apple/cases/` named in `OPEN` of
`tests/apple_compare.rs`, which refuses a case directory it does not list
and does not run these; `reviews/result.md` of the ChainArgos pklr area
describes them.

- `gap03_super_read`, `gap03_super_amend`, `gap03_extends_method`,
  `gap03_local_not_override`, `gap03_two_levels_override`: an amended module
  read through an importer loses the members its base declares, when the
  amender reads them through `super`, overrides them with a method or a
  `local` of the same name, or overrides the member that reads a failing one.
- `gap01_nested_local_reads_child`, `_plain`: a body `local` that reads a
  nested child object of the same body.
- `gap02_lambda_before_method`, `gap07_mutual`: a lambda that calls a method
  of its class before the property; mutually recursive local functions.
- `gap08_type_any`: `new Any {}` is accepted.
- `r10_self_amend_twice`: `((module) { lim = 3 }) { lim = 4 }.y` in the
  module being evaluated fails with "Cannot find property `y`" where Pkl
  gives 4. The copy of the in-flight module evaluates its members at once,
  and this member amends the copy while it is being built; Pkl never reads
  that member. An error, not a wrong value.
- `r11_f1_module_copies`: a module with several members that each amend
  `this`, `module` or a copy of it, one copying another (`res7 = (res3) {
  ... }`), runs past a minute where Pkl gives the values at once. Each copy
  evaluates every member, and a member that copies a finished copy is not
  cut, so the copies nest without end until the depth limit. A module copy
  pushes no receiver, so the cut cannot key on the copy's receiver.
- `r11_f1_object_self_recursion`: a member that reads itself through an
  amendment of its own object (`r = if (n < 3) (this) { n = super.n + 1 }.r
  else n`) fails with "Circular reference" where Pkl gives 3. The copy that
  `(this) { ... }` makes evaluates every member at once, so the member that
  amends the copy is cut at its first repeat, as a module's is. An error, not
  a wrong value.
- `gap13_s2_self_listing_amended`: an imported module's member that reads
  itself (a Listing `x = new Listing { k; x[0] + 1 }`, a Mapping, a body
  `x { a = k; b = x.a + 1 }`, a member that reads such a member) keeps its
  own evaluated elements when the amender changes `k`.
- `gap13_s2_chain_forward` (pklr's output is right, but slow): a chain of modules that amend one another's
  hidden members, where the member reads a `local` that reads a member
  declared later in its module, is still exponential in the chain's depth
  (16 levels: 21 s; Apple pkl is instant). The same chain with that member
  declared first is fast.
- `gap13_s2_chain_constrained` (right output, 30 s in a debug build): the same chain with a constrained type on the
  amended member (`hidden x: m0(v >= 0) = (m0) {}`), and members read through
  `this`, `module` or a method, are evaluated again for every amendment.

Reported upstream: https://github.com/jdx/pklr/issues/570 (the `local` fault).
