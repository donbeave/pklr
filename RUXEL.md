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

## Known faults that are not fixed here

- A `local` property or function reads the value from before an amendment.
  With a default the output is wrong without an error.
  Reported upstream: https://github.com/jdx/pklr/issues/570
  Until it is fixed, do not use `local` for anything that reads an amendable
  property: use `hidden` for a property and a plain `function` for a function.

- A type constraint is not checked when a child module overrides an inherited
  property: `v: Int(this <= 10) = 0`, then `v = 20`, evaluates.

A fix is on the branch `ruxel/gap1-local-late-binding` and is not carried
here: it changes 11 files (+320/-91) and a public type, and fixing this fault
alone does not make the affected configurations evaluate.
