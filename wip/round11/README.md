# Round 11 work in progress (handoff, 22 Dec 03:05)

Nothing here is built or run. Move it into place, then delete this folder.

## f3-outer.patch (finding 3, not built, not tested)

`outer` is bound only with its source: the enclosing `this`. Apply it on
the branch tip with `git apply wip/round11/f3-outer.patch`.

- `entries.rs`: a new `bind_outer(child_scope, scope)` binds `outer` to the
  enclosing `this`, and only in a body that is not a generator body
  (`receiver_members.is_none()`) and that mentions `outer`. The old
  `refs.contains("outer")` branch is gone.
- `listing.rs`: the listing body uses `bind_outer`.
- `analysis.rs`: `ModuleNames { this, outer }` tracks which names stand for
  the module in a body, a constraint and a class body.

Cases it is meant to turn green: `r11_f3_outer_class`, `_get_class`,
`_hidden`, `_import`, `_module`, `_to_map`. `lex1` and `lex4` stay wrong.

## f2-cases (finding 2, three more cases, no expected file yet)

Make each into a case: copy the folder to `tests/apple/cases/`, run
`PKL=<pkl 0.33.1> scripts/apple-expected.sh <name>` and add it to `cases!`.
Pkl 0.33.1 gave (checked 22 Dec):

| Case | Pkl | pklr at fc2883d |
|---|---|---|
| `r11_f2_cycle_list` | `{"ax":1,"res":80,"res2":false,"res3":80,"res4":[{"port":80,"x":1}]}` | error: no property `port` in a `Dynamic` |
| `r11_f2_cycle_member` | `{"ax":1,"bb":{"n":1,"aa":{"port":80,"x":1}}}` | `aa` is `{}` |
| `r11_f2_cycle_function` | `{"ax":1,"res":80,"res2":true}` | error |
