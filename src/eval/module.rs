//! Evaluating a module body, including the late-binding passes that settle
//! properties which read members a later module overrides.

use super::*;

/// What a module inherits from the module it amends or extends.
#[derive(Default)]
struct ModuleBase {
    /// The base module's members: this module's starting values.
    members: ObjectMap,
    /// The base's properties, evaluated again once this module's overrides
    /// are in scope.
    late_properties: Vec<Arc<Property>>,
    /// The base module's members, which `super` reads.
    super_members: Option<ObjectMap>,
    /// The name of the module `super` stands for.
    super_name: Option<String>,
}

/// The members a module body evaluated.
struct ModuleMembers<'b> {
    /// The classes, and type aliases to classes, the body declares.
    class_names: std::collections::HashSet<Name>,
    /// The non-local properties that evaluated, by name.
    evaluated: HashMap<&'b str, Value>,
    /// The members that failed, with their errors.
    failed: HashMap<&'b str, String>,
}

/// What a union property without a selected default fails with.
const NO_SELECTED_DEFAULT: &str = "has no selected default";

/// What an amending or extending module's assigned values are checked
/// against (see `Evaluator::plain_override_type_failures`).
struct OverrideCheck<'a> {
    /// The key the module is saved under.
    path: &'a Path,
    body: &'a Body,
    /// The effective properties the module inherits.
    inherited: &'a [Arc<Property>],
    scope: &'a Scope,
    /// The public members as every module of the chain left them.
    public: &'a ObjectMap,
    /// Where a type is checked when no module of the chain declares it.
    fallback_scope: &'a Scope,
    depth: usize,
}

/// The scopes the types of inherited properties resolve in, by the key of the
/// module that declared them (see `Evaluator::declaring_type_scope`). `bases`
/// hold what a type's names resolve in; `checks` add the declarer's `local`
/// members, which only a constraint reads and which are costly to evaluate.
#[derive(Default)]
struct DeclaringScopes {
    bases: HashMap<PathBuf, Option<Scope>>,
    checks: HashMap<PathBuf, Scope>,
}

/// The failure an error stands for that was raised while a value was checked
/// against a type, or the error itself when it is not one of the value's.
/// A constraint that fails to evaluate fails the value, as in pkl, whatever
/// its message says; cancellation, the recursion limit and every error of
/// evaluation as a whole propagate.
fn constraint_error_failure(error: Error) -> Result<Option<String>> {
    match error {
        error if !super::failed::is_member_failure(&error) => Err(error),
        Error::Eval(message) => Ok(Some(message)),
        error => Err(error),
    }
}

/// Whether a read of `name` reaches the object around the code, and so any of
/// its members: `this`, `module`, `super` and `outer`. Every pass that decides
/// which members a change reaches must treat these alike.
fn names_enclosing_object(name: &str) -> bool {
    matches!(name, "this" | "module" | "super" | "outer")
}

impl Evaluator {
    /// The value of a module whose scope names its file: an instance of the
    /// module's class. A scope that does not know its module keeps the plain
    /// value.
    pub(super) fn module_with_class(&self, props: &Arc<ObjectMap>, scope: &Scope) -> Value {
        let Some(namespace) = scope.type_namespace.as_deref() else {
            return Value::Object(Arc::clone(props), None);
        };
        let name = self.module_names.get(namespace).map_or_else(
            || {
                let file = namespace.rsplit(['/', '\\']).next().unwrap_or(namespace);
                file.strip_suffix(".pkl").unwrap_or(file)
            },
            String::as_str,
        );
        Value::Object(
            Arc::clone(props),
            Some(module_binding_source(name, namespace)),
        )
    }

    /// What a value of `module` says of the module: its name, which is that
    /// of the module it amends if it amends one, and whether its source's
    /// entries can declare all its properties.
    fn module_identity(&mut self, module: &Module, path: &Path) -> ModuleIdentity {
        ModuleIdentity {
            name: self.amended_module_name(module, path).into(),
            declares_all: !self.inherits_stdlib_module(module, path),
        }
    }

    /// Parse a module, keeping the declarations `pkl:reflect` describes for
    /// when it is evaluated. They stay outside the public `Module`.
    pub(super) fn parse_registered(
        &mut self,
        tokens: &[crate::lexer::Token],
        source: &str,
        name: &str,
    ) -> Result<Module> {
        let (module, declarations) = parser::parse_named_declarations(tokens, source, name)?;
        if self.method_bodies.len() >= 4096 {
            self.method_bodies.retain(|_, body| body.strong_count() > 0);
        }
        collect_method_bodies(&module.body, &mut self.method_bodies);
        if !declarations.is_empty() {
            if self.parsed_declarations.len() >= 64 {
                self.parsed_declarations
                    .retain(|_, (body, _)| body.strong_count() > 0);
            }
            self.parsed_declarations.insert(
                Arc::as_ptr(&module.body) as usize,
                (Arc::downgrade(&module.body), declarations),
            );
        }
        Ok(module)
    }

    /// The annotations of the module's classes and type aliases as entries
    /// for import analysis, which its own entries do not carry.
    fn declaration_annotation_entries(&self, module: &Module) -> Vec<Entry> {
        let key = Arc::as_ptr(&module.body) as usize;
        let Some((body, declarations)) = self.parsed_declarations.get(&key) else {
            return Vec::new();
        };
        if !body
            .upgrade()
            .is_some_and(|b| Arc::ptr_eq(&b, &module.body))
        {
            return Vec::new();
        }
        declarations
            .iter()
            .flat_map(|declaration| {
                let methods = declaration
                    .bodyless_methods
                    .iter()
                    .flat_map(|method| &method.annotations);
                declaration.annotations.iter().chain(methods)
            })
            .map(|annotation| Entry::Elem(annotation_instance(annotation)))
            .chain(declarations.iter().flat_map(|declaration| {
                // A bodyless method's types name imports its entries do not;
                // a type test walks them as any other type.
                declaration.signatures.iter().flat_map(|signature| {
                    signature
                        .parameters
                        .iter()
                        .filter_map(|(_, ty)| ty.as_ref())
                        .chain(signature.return_type.as_ref())
                        .map(|ty| {
                            Entry::Elem(Expr::Is(Box::new(Expr::Null), without_default_marks(ty)))
                        })
                })
            }))
            .collect()
    }

    pub(super) fn eval_module(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
    ) -> Result<Value> {
        self.eval_module_with_scope(module, path, depth, None, None)
    }

    /// The key of the saved scope of the local module `module` amends or
    /// extends.
    fn parent_module_key(&mut self, module: &Module, path: &Path) -> Option<PathBuf> {
        let uri = module.amends.as_ref().or(module.extends.as_ref())?;
        // The base the module loaded, however it was found. A module that
        // no longer amends or extends anything has none, whatever an earlier
        // load of it recorded.
        if let Some(base) = self.inherited_bases.get(path) {
            return Some(base.clone());
        }
        if uri.contains("://") && !uri.starts_with("file://") {
            return None;
        }
        self.local_file_path(path, uri).ok()
    }

    /// The names of the classes and type aliases an importer can use as
    /// `m.Name`: the module's own that are not `local`, and those it inherits.
    fn exported_types(&mut self, module: &Module, path: &Path) -> HashSet<Arc<str>> {
        let mut exported: HashSet<Arc<str>> = self
            .parent_module_key(module, path)
            .and_then(|parent| self.module_scopes.get(&parent))
            .map(|base| base.exported_types.clone())
            .unwrap_or_default();
        for entry in module.body.iter() {
            match entry {
                Entry::ClassDef(name, modifiers, ..) if !modifiers.contains(&Modifier::Local) => {
                    exported.insert(name.as_str().into());
                }
                Entry::TypeAlias(name, ..) if !module.local_type_aliases.contains(name) => {
                    exported.insert(name.as_str().into());
                }
                _ => {}
            }
        }
        exported
    }

    /// For each type alias `path` inherits from the module it amends or
    /// extends, the module that declares it. Aliases the module declares
    /// itself, and those of a base that is not a local file, are left out.
    fn inherited_alias_definers(
        &mut self,
        module: &Module,
        path: &Path,
        type_aliases: &crate::value::TypeAliasMap,
    ) -> HashMap<Arc<str>, PathBuf> {
        let mut definers = HashMap::default();
        let Some(parent) = self.parent_module_key(module, path) else {
            return definers;
        };
        let Some(base) = self.module_scopes.get(&parent) else {
            return definers;
        };
        for name in type_aliases.keys() {
            let own = module
                .body
                .iter()
                .any(|entry| matches!(entry, Entry::TypeAlias(own, ..) if own == &**name));
            if own || !base.type_aliases.contains_key(name) {
                continue;
            }
            let definer = base
                .alias_definers
                .get(name)
                .cloned()
                .unwrap_or_else(|| parent.clone());
            definers.insert(name.clone(), definer);
        }
        definers
    }

    /// Layer the scope of the base `base` that `child` amends or extends into
    /// `scope`, and remember it as the child's base.
    ///
    /// An import is evaluated only for the fields its importer reads, so when
    /// the child imports the same module as the base under the same name, the
    /// base's value lacks the fields only the child reads. Both views are kept,
    /// the base's winning for members both have. A name bound to a different module keeps the
    /// base's binding, which the base's inherited type aliases resolve through.
    fn layer_inherited_scope(
        &mut self,
        module: &Module,
        child: &Path,
        base: &Path,
        scope: &mut Scope,
    ) {
        self.inherited_bases
            .insert(child.to_path_buf(), base.to_path_buf());
        // Only names the base binds too can lose fields, so look at those.
        let mut shared: Vec<Name> = Vec::new();
        if self.module_scopes.contains_key(base) {
            // The alias is the one `bind_imports` binds: the stem of the file
            // the import resolves to, so a query or fragment on the URI is not
            // in it.
            for import in module.imports.iter().filter(|import| !import.is_glob) {
                let alias = match (&import.alias, remote_import_alias(&import.uri)) {
                    (Some(alias), _) => alias.clone(),
                    (None, Some(alias)) => alias,
                    (None, None)
                        if import.uri.contains("://") && !import.uri.starts_with("file://") =>
                    {
                        continue;
                    }
                    (None, None) => {
                        let resolved = self.resolve_relative(child, &import.uri);
                        let uri = resolved.as_deref().unwrap_or(&import.uri);
                        let Ok(import_path) = self.local_file_path(child, uri) else {
                            continue;
                        };
                        default_import_alias(&import_path)
                    }
                };
                let name = name_of(&alias);
                if self
                    .module_scopes
                    .get(base)
                    .is_some_and(|inherited| inherited.values.contains_key(&*name))
                {
                    shared.push(name);
                }
            }
        }
        if shared.is_empty() {
            self.layer_module_scope(base, scope, true);
            return;
        }
        let identities = scope.flatten_module_identities();
        let own: Vec<(Name, Value, String)> = shared
            .into_iter()
            .filter_map(|name| {
                let value = scope.get(&name)?.clone();
                let identity = identities.get(&*name)?.clone();
                Some((name, value, identity))
            })
            .collect();
        self.layer_module_scope(base, scope, true);
        let identities = scope.flatten_module_identities();
        for (name, own_value, own_identity) in own {
            if identities.get(&*name) != Some(&own_identity) {
                continue;
            }
            let Some(inherited) = scope.get(&name) else {
                continue;
            };
            if let Some(merged) = merge_partial_module_values(inherited, &own_value) {
                scope.declare_name(name.clone(), merged);
                scope.set_module_identity(name, own_identity);
            }
        }
    }

    /// `prop`, a member of an imported module, as an amendment of the module
    /// evaluates it. Evaluating every member again for each amendment costs a
    /// module's size per `(lib) {}`, and compounds along a chain of modules
    /// that amend one another's members, where Pkl evaluates only what is
    /// read. So a member keeps what the module's own evaluation made of it
    /// when the amendment cannot change that:
    ///
    /// - one that reads no other member of the module (and has no constraint
    ///   to check against one) is that value however it is amended;
    /// - one that reads members is a function of the values it reads, which
    ///   it remembers (the way a `local` read by an amending module does), so
    ///   an amendment that leaves them as they are does not evaluate it again.
    ///   An import is no input: the module it names is the same one whichever
    ///   amendment reads it, though an import cycle builds its value anew for
    ///   each level it unrolls.
    ///
    /// A member read through `this`, `module`, `super`, `outer`, a computed
    /// key or a method is no function of the names it mentions, and is
    /// evaluated for every amendment.
    fn settled_member(
        &self,
        prop: &Arc<Property>,
        scope: &Scope,
        member_names: &HashSet<Name>,
    ) -> Arc<Property> {
        let unreadable = |name: &Name| {
            matches!(
                &**name,
                "this" | "module" | "super" | "outer" | DYNAMIC_SIBLING_REF
            )
        };
        let reads_a_member = |name: &Name| {
            unreadable(name)
                || member_names.contains(name)
                || (scope.module_identity(name).is_none()
                    && scope.get(name).is_some_and(|value| {
                        !matches!(value, Value::Object(_, Some(source))
                            if source.kind == ObjectKind::Class)
                    }))
        };
        if prop.is_method
            || has_modifier(&prop.modifiers, Modifier::Local)
            || (prop.value.is_none() && prop.body.is_none())
            || prop
                .type_ann
                .as_ref()
                .is_some_and(|ty| type_has_constraint(ty, scope))
        {
            return Arc::clone(prop);
        }
        let Some(own) = scope
            .get(&prop.name)
            .filter(|value| !matches!(value, Value::Failed(_) | Value::Lambda(..)))
            .cloned()
        else {
            return Arc::clone(prop);
        };
        let refs = property_reference_names(prop);
        let settled = |expr: Expr, bindings: Vec<(Name, LocalBinding)>| {
            Arc::new(Property {
                value: Some(Expr::TemplateLocals(
                    LocalBindings(Arc::new(bindings)),
                    Box::new(expr),
                )),
                body: None,
                ..(**prop).clone()
            })
        };
        if !refs.iter().any(reads_a_member) {
            return settled(
                Expr::Ident(SETTLED.into()),
                vec![(nm(SETTLED), LocalBinding::Value(own))],
            );
        }
        let opaque = |name: &Name| {
            unreadable(name)
                // A member that reads itself (`x = new Listing { 1; x[0] }`).
                || *name == prop.name
                || (member_names.contains(name)
                    && !scope.get(name).is_some_and(|value| {
                        !matches!(value, Value::Failed(_) | Value::Lambda(..))
                    }))
                || scope
                    .get(name)
                    .is_some_and(|value| matches!(value, Value::Lambda(..)))
        };
        if prop.value.is_none() || refs.iter().any(opaque) {
            return Arc::clone(prop);
        }
        let mut reads: Vec<Name> = refs
            .iter()
            .filter(|name| **name != prop.name && scope.module_identity(name).is_none())
            .cloned()
            .collect();
        reads.sort();
        let inputs: LateInputs = reads
            .iter()
            .filter_map(|name| Some((name.clone(), scope.get(name)?.clone())))
            .collect();
        let late = LateLocal::new(
            Arc::clone(prop),
            Arc::new(LocalTypes::default()),
            Some(reads.into()),
        );
        late.remember(inputs, own);
        settled(
            Expr::Ident(SETTLED.into()),
            vec![(nm(SETTLED), LocalBinding::Late(Arc::new(late)))],
        )
    }

    /// Whether a module the one at `child` amends or extends, directly or
    /// through its bases, had saved no scope when `child` layered it: it was
    /// still being evaluated, so `child`'s scope lacks what it binds.
    fn inherits_unfinished_module(&self, child: &Path) -> bool {
        let mut current = child;
        // Each step follows one recorded base, so a cycle stops here too.
        for _ in 0..self.inherited_bases.len() {
            let Some(base) = self.inherited_bases.get(current) else {
                return false;
            };
            if !self.module_scopes.contains_key(base) {
                return true;
            }
            current = base;
        }
        false
    }

    /// `path` is the key a module is saved under, or its namespace.
    pub(super) fn layer_evaluated_module_scope(&self, path: &Path, scope: &mut Scope) {
        let key = match path.to_str().and_then(|name| self.scope_keys.get(name)) {
            Some(key) if !self.module_scopes.contains_key(path) => key,
            _ => path,
        };
        self.layer_module_scope(key, scope, false);
    }

    /// Bind the `local` members the module saved for `path` declares into
    /// `scope`, so its classes evaluated for a module inheriting them still
    /// read them.
    fn bind_module_locals(&self, path: &Path, scope: &mut Scope) {
        self.bind_module_locals_except(path, scope, |_| false);
    }

    /// [`Self::bind_module_locals`], leaving out each name `skip` accepts.
    fn bind_module_locals_except(
        &self,
        path: &Path,
        scope: &mut Scope,
        skip: impl Fn(&str) -> bool,
    ) {
        let Some(saved) = self.module_scopes.get(path) else {
            return;
        };
        for name in &saved.local_names {
            if skip(name) {
                continue;
            }
            if let Some(value) = saved.values.get(&**name) {
                scope.set_name(name_of(name), value.clone());
            }
            if let Some(ty) = saved.type_aliases.get(&**name) {
                scope.set_type_alias(name.clone(), ty.clone());
                let marker = type_alias_marker(name);
                if let Some(value) = saved.values.get(marker.as_str()) {
                    scope.set_name(name_of(&marker), value.clone());
                }
            }
        }
    }

    /// The keys of the modules `path` amends or extends, the nearest first.
    fn inherited_chain(&self, path: &Path) -> Vec<&Path> {
        let mut chain: Vec<&Path> = Vec::new();
        let mut current = path;
        while let Some(base) = self.inherited_bases.get(current) {
            if chain.contains(&base.as_path()) {
                break;
            }
            chain.push(base);
            current = base;
        }
        chain
    }

    /// The key of the module, among those `path` amends or extends, that
    /// declares the property `name` with a type: the type's constraints and
    /// aliases resolve in its scope.
    fn declaring_module(&self, path: &Path, name: &str) -> Option<PathBuf> {
        self.inherited_chain(path)
            .into_iter()
            .find(|base| {
                self.module_scopes
                    .get(*base)
                    .is_some_and(|saved| saved.typed_properties.contains(name))
            })
            .map(Path::to_path_buf)
    }

    /// The scope the module that declares the inherited property `name` with
    /// a type resolves that type's names in, `None` when no module `path`
    /// amends or extends declares it or its scope is not saved yet.
    fn declared_type_site(&mut self, path: &Path, name: &str) -> Option<Scope> {
        let declarer = self.declaring_module(path, name)?;
        let identity = self.module_type_namespace(&declarer);
        self.saved_type_scope(&declarer, &identity)
    }

    /// The type the module that declares the inherited property `name` gave it,
    /// as written there: the copy an amending module inherits has the reads of
    /// the members that module redeclares `local` bound for evaluation in its
    /// own scope, which a constraint is not.
    fn declared_type(&self, path: &Path, name: &str) -> Option<crate::parser::TypeExpr> {
        let declarer = self.declaring_module(path, name)?;
        self.module_scopes
            .get(&declarer)?
            .late_properties
            .iter()
            .find(|prop| &*prop.name == name)?
            .type_ann
            .clone()
    }

    /// The scope the type `ty` of the inherited property `name` resolves in,
    /// kept in `scopes`, or `None` when no module `check.path` amends or
    /// extends declares it. The declarer's `local` members are evaluated only
    /// when `ty` holds a constraint to read them.
    fn declaring_type_scope<'s>(
        &mut self,
        check: &OverrideCheck<'_>,
        name: &str,
        ty: &crate::parser::TypeExpr,
        scopes: &'s mut DeclaringScopes,
    ) -> Result<Option<&'s Scope>> {
        let Some(declarer) = self.declaring_module(check.path, name) else {
            return Ok(None);
        };
        if !scopes.bases.contains_key(&declarer) {
            let found = self.declaring_base_scope(&declarer, check);
            scopes.bases.insert(declarer.clone(), found);
        }
        let Some(base) = scopes.bases.get(&declarer).and_then(Option::as_ref) else {
            return Ok(None);
        };
        if !type_has_constraint(ty, base) {
            return Ok(Some(base));
        }
        if !scopes.checks.contains_key(&declarer) {
            let found = self.declaring_check_scope(&declarer, check.depth, base.clone())?;
            scopes.checks.insert(declarer.clone(), found);
        }
        Ok(scopes.checks.get(&declarer))
    }

    /// The scope the type of a property that the module saved under
    /// `declarer` declares resolves its names in. Its aliases, classes and
    /// imports are the module's own. The members it reads are the module being
    /// evaluated's, as they are where the type is checked: the values the
    /// amending modules gave its public properties in `check.public`, and
    /// `module` as that module.
    fn declaring_base_scope(
        &mut self,
        declarer: &Path,
        check: &OverrideCheck<'_>,
    ) -> Option<Scope> {
        let identity = self.module_type_namespace(declarer);
        let mut root = self.saved_type_scope(declarer, &identity)?;
        // Aliases the module inherits resolve where their module declares them.
        root.alias_module = Some(Arc::new(declarer.to_path_buf()));
        let saved = self.module_scopes.get(declarer)?;
        let mut scope = root.child();
        for prop in &saved.late_properties {
            if let Some(value) = check.public.get(&*prop.name) {
                scope.set_name(prop.name.clone(), value.clone());
            }
        }
        // Where the module's own members are evaluated, `this` is `module`.
        if let Some(module) = check.scope.get("module") {
            scope.set("module", module.clone());
            scope.set("this", module.clone());
        }
        Some(scope)
    }

    /// `base` with the `local` members of the module saved under `declarer`
    /// evaluated again against the values `base` holds, as for the properties
    /// the amending module inherits. A `local` member of an amending module is
    /// no member of the declarer, so it is not seen.
    fn declaring_check_scope(
        &mut self,
        declarer: &Path,
        depth: usize,
        base: Scope,
    ) -> Result<Scope> {
        let Some(saved) = self.module_scopes.get(declarer) else {
            return Ok(base);
        };
        let locals = LocalBindings(Arc::new(saved.locals.clone()));
        self.template_scope(&locals, &base, depth)
    }

    /// `scope` with the `local` members of every module `path` amends or
    /// extends, for checking a value against a type one of them declared, or
    /// `None` when they declare no `local` member. The nearest base's members
    /// win. The module's own expressions never see this scope.
    fn inherited_type_scope(&self, path: &Path, scope: &Scope) -> Option<Scope> {
        let chain = self.inherited_chain(path);
        if !chain.iter().any(|base| {
            self.module_scopes
                .get(*base)
                .is_some_and(|saved| !saved.local_names.is_empty())
        }) {
            return None;
        }
        let mut check_scope = scope.child();
        for (index, base) in chain.iter().enumerate().rev() {
            // A public member of a nearer module keeps its name: the types
            // that module declares name it, not a farther base's `local`.
            let nearer = &chain[..index];
            self.bind_module_locals_except(base, &mut check_scope, |name| {
                nearer.iter().any(|near| {
                    // Only the classes, type aliases and properties a module
                    // declares or inherits count, never a built-in such as
                    // `Duration` that its saved scope also holds.
                    self.module_scopes.get(*near).is_some_and(|saved| {
                        !saved.local_names.contains(name)
                            && (saved.exported_types.contains(name)
                                || saved.late_properties.iter().any(|prop| {
                                    *prop.name == *name
                                        && !has_modifier(&prop.modifiers, Modifier::Local)
                                }))
                    })
                })
            });
        }
        Some(check_scope)
    }

    /// Layer the scope saved for `path` into `scope`. A module that amends or
    /// extends it (`inheriting`) gets all but the members it declares `local`.
    fn layer_module_scope(&self, path: &Path, scope: &mut Scope, inheriting: bool) {
        let Some(inherited) = self.module_scopes.get(path) else {
            return;
        };
        // A type alias is bound under a marker name too.
        let hidden = |name: &str| {
            inheriting
                && inherited
                    .local_names
                    .contains(name.strip_prefix(TYPE_ALIAS_MARKER_PREFIX).unwrap_or(name))
        };
        for (name, value) in inherited.values.iter() {
            if &**name != "this" && &**name != "module" && !hidden(name) {
                scope.set_name(name.clone(), value.clone());
            }
        }
        for (name, ty) in inherited.type_aliases.iter() {
            if !hidden(name) {
                scope.set_type_alias(name.clone(), ty.clone());
            }
        }
        // The imports the inherited aliases name keep their modules.
        for (name, identity) in &inherited.module_identities {
            if scope.get(name).is_some() {
                scope.set_module_identity(name.clone(), identity.clone());
            }
        }
    }

    /// Make the type aliases the module imported as `alias` declares
    /// available as `alias.Name`. Each is written for the importer: names the
    /// module declares in its body become `alias.Name` too, so the alias
    /// resolves from here to what it meant there.
    pub(super) fn bind_import_type_aliases(
        &mut self,
        scope: &mut Scope,
        alias: &str,
        path: &Path,
        imported: &Value,
        used: Option<&HashSet<Name>>,
    ) {
        // The common case: the importer's key is the module's own.
        let key = if self.module_scopes.contains_key(path) {
            path.to_path_buf()
        } else {
            self.canonicalize_io(path)
                .ok()
                .filter(|key| self.module_scopes.contains_key(key))
                .unwrap_or_else(|| path.to_path_buf())
        };
        let Some(snapshot) = self.module_scopes.get(&key) else {
            return;
        };
        let all_aliases = &snapshot.type_aliases;
        if all_aliases.is_empty() {
            return;
        }
        // When the importer reads only some fields of the module, bind the
        // aliases it names, and those their bodies name in turn. Binding the
        // rest only grows every scope that captures this one.
        let selected: Option<TypeAliasMap> = used.map(|used| {
            let mut chosen = TypeAliasMap::default();
            for field in used {
                let head = field.split('.').next().unwrap_or(field);
                if let Some((name, ty)) = all_aliases.get_key_value(head) {
                    chosen.insert(name.clone(), ty.clone());
                }
            }
            let mut grown = !chosen.is_empty();
            while grown {
                grown = false;
                for (name, ty) in all_aliases.iter() {
                    // An alias the module imported is keyed `lib#A` and written
                    // `lib.A` in a body, which mentions both of its names.
                    let (root, member) = name.split_once('#').unwrap_or((name, name));
                    if !chosen.contains_key(name)
                        && chosen.values().any(|body| {
                            type_mentions(body, name)
                                || (name.contains('#')
                                    && type_mentions(body, root)
                                    && type_mentions(body, member))
                        })
                    {
                        chosen.insert(name.clone(), ty.clone());
                        grown = true;
                    }
                }
            }
            chosen
        });
        let aliases = selected.as_ref().unwrap_or(all_aliases);
        if aliases.is_empty() {
            return;
        }
        let members = match imported {
            Value::Object(members, _) => Some(members),
            _ => None,
        };
        // A class the module declares is not always among the members the
        // importer asked for, so bind the ones an alias names as `alias.Name`.
        let classes = std::cell::RefCell::new(Vec::new());
        let declared = |name: &str| {
            if aliases.contains_key(name) || members.is_some_and(|m| m.contains_key(name)) {
                return true;
            }
            let found = snapshot
                .values
                .get(name)
                .or_else(|| dotted_snapshot_value(&snapshot.values, name));
            match found {
                Some(class @ Value::Object(_, Some(source)))
                    if source.kind == ObjectKind::Class =>
                {
                    classes.borrow_mut().push((name.to_string(), class.clone()));
                    true
                }
                _ => false,
            }
        };
        let qualified: Vec<_> = aliases
            .iter()
            .filter(|(name, _)| !name.contains('.'))
            .map(|(name, ty)| {
                (
                    name,
                    qualify_alias_body(ty, alias, &declared),
                    type_mentions(ty, "outer"),
                    type_has_constraint(ty, &Scope::default()),
                )
            })
            .collect();
        let bound = classes.into_inner();
        for (name, ty, reads_outer, constrained) in qualified {
            // The importer reaches an alias the module imported (`lib#A`) as
            // `alias.lib.A`, which `alias_of` looks up as `alias#lib.A`.
            let key = name.replacen('#', ".", 1);
            scope.set_type_alias(format!("{alias}#{key}"), ty);
            if constrained {
                scope.set_type_alias(
                    format!("{CONSTRAINED_ALIAS_PREFIX}{alias}#{key}"),
                    crate::parser::TypeExpr::Named("constrained".into()),
                );
            }
            // The qualified body drops the constraint that reads `outer`, so
            // the importer's bodies are told to bind it.
            if reads_outer {
                scope.set_type_alias(
                    format!("{OUTER_READER_PREFIX}{alias}#{name}"),
                    crate::parser::TypeExpr::Named("outer".into()),
                );
            }
        }
        for (name, class) in bound {
            scope.declare(format!("{alias}.{name}"), class);
        }
    }

    pub(super) fn inherited_late_properties(&self, path: &Path) -> Vec<Arc<Property>> {
        self.module_scopes
            .get(path)
            .map(|snapshot| snapshot.late_properties.clone())
            .unwrap_or_default()
    }

    /// The object member `prop` builds without the members that read `prop`
    /// itself, directly or through other members: what `foo.b` and
    /// `module.foo.b` can see while `foo` is still being built. `None` when
    /// `prop` does not read itself or the rest does not build.
    fn partial_self_reading_member(
        &mut self,
        prop: &Property,
        scope: &Scope,
        depth: usize,
    ) -> Option<Value> {
        let body = prop.body.as_ref()?;
        if !property_reference_names(prop).contains(&prop.name) {
            return None;
        }
        let refs: Vec<(Name, HashSet<Name>)> = body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(member) => {
                    Some((member.name.clone(), property_reference_names(member)))
                }
                _ => None,
            })
            .collect();
        let mut excluded: HashSet<Name> = HashSet::default();
        loop {
            let before = excluded.len();
            for (name, reads) in &refs {
                if reads.contains(&prop.name) || reads.iter().any(|read| excluded.contains(read)) {
                    excluded.insert(name.clone());
                }
            }
            if excluded.len() == before {
                break;
            }
        }
        let kept: Vec<Entry> = body
            .iter()
            .filter(|entry| !matches!(entry, Entry::Property(member) if excluded.contains(&member.name)))
            .cloned()
            .collect();
        let partial = Property {
            body: Some(Arc::new(kept)),
            ..prop.clone()
        };
        self.eval_property_with(&partial, scope, depth, true)
            .ok()
            .flatten()
    }

    /// A base module's own expressions keep reading the members they were
    /// written against: a `local` member is never overridden, whether the base
    /// or this module declares it. Bind those members' base values around the
    /// inherited properties that read them.
    fn shadow_inherited_locals(
        &mut self,
        module: &Module,
        path: &Path,
        late_inherited: &mut [Arc<Property>],
    ) {
        if late_inherited.is_empty() {
            return;
        }
        let Some(base_path) = self.parent_module_key(module, path) else {
            return;
        };
        let Some(base) = self.module_scopes.get(&base_path) else {
            return;
        };
        let mut shadowed: Vec<(Name, LocalBinding)> = Vec::new();
        for entry in module.body.iter() {
            let (name, child_local, is_class) = match entry {
                Entry::Property(prop) => (
                    prop.name.clone(),
                    has_modifier(&prop.modifiers, Modifier::Local),
                    false,
                ),
                Entry::ClassDef(name, modifiers, ..) => (
                    Name::from(name.as_str()),
                    modifiers.contains(&Modifier::Local),
                    true,
                ),
                _ => continue,
            };
            // The base's own locals are bound below.
            if base.locals.iter().any(|(local, _)| *local == name) {
                continue;
            }
            let Some(value) = base.values.get(name.as_ref()) else {
                continue;
            };
            let base_member = if is_class {
                base.exported_types.contains(name.as_ref())
            } else {
                base.late_properties.iter().any(|prop| prop.name == name)
            };
            if base_member && !child_local {
                continue;
            }
            // The base keeps reading the member of the module, which an
            // amendment of this module gives its value.
            shadowed.push(if base_member && !is_class {
                member_binding(&name, "module")
            } else {
                (name, LocalBinding::Value(value.clone()))
            });
        }
        // The base's own `local` members are out of this module's scope, so
        // only these bindings reach them.
        for name in &base.local_names {
            if shadowed.iter().any(|(bound, _)| **bound == **name)
                || base.locals.iter().any(|(local, _)| **local == **name)
            {
                continue;
            }
            if let Some(value) = base.values.get(&**name) {
                shadowed.push((name_of(name), LocalBinding::Value(value.clone())));
            }
        }
        // Last, so late ones read the bindings above.
        shadowed.extend(base.locals.iter().cloned());
        for prop in late_inherited.iter_mut() {
            if let Entry::Property(wrapped) =
                shadow_local_reads(&Entry::Property(prop.clone()), &shadowed)
            {
                *prop = wrapped;
            }
        }
    }

    /// The member view a derived module exposes through `super`.
    ///
    /// A module's rendered value omits hidden properties and methods, but Pkl
    /// makes hidden properties available through `super`. Use the completed
    /// module scope and its declared properties instead of its rendered object
    /// so classes, locals, and output declarations remain absent. A module
    /// being amended cannot invoke base supermethods, unlike one extending it.
    pub(super) fn module_super_members(
        &self,
        path: &Path,
        fallback: &ObjectMap,
        include_methods: bool,
    ) -> ObjectMap {
        let Some(snapshot) = self.module_scopes.get(path) else {
            return fallback.clone();
        };

        let mut members = ObjectMap::default();
        for prop in &snapshot.late_properties {
            if prop.is_method && !include_methods {
                continue;
            }
            if let Some(value) = snapshot.values.get(prop.name.as_ref()) {
                members.insert(prop.name.clone(), value.clone());
            }
        }
        members
    }

    pub(super) fn eval_module_with_scope(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        inherited_scope: Option<Scope>,
        requested_fields: Option<HashSet<Name>>,
    ) -> Result<Value> {
        if crate::stack::too_deep(depth, self.max_depth) {
            crate::stack::limit_hit();
            return Err(Error::Eval(format!(
                "max import depth {} exceeded",
                self.max_depth
            )));
        }
        self.open_bodies.push(Arc::clone(&module.body));
        self.open_modules.push(OpenModule {
            path: path.to_path_buf(),
            declarations: None,
            locals: Vec::new(),
        });
        let result = self.eval_open_module(module, path, depth, inherited_scope, requested_fields);
        self.open_modules.pop();
        self.open_bodies.pop();
        result
    }

    fn eval_open_module(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        inherited_scope: Option<Scope>,
        requested_fields: Option<HashSet<Name>>,
    ) -> Result<Value> {
        self.check_cancelled()?;
        self.check_module_path_allowed(path)?;
        self.prefetch_remote_imports(module, path);
        if let Some(name) = &module.name {
            let identity = self.module_type_namespace(path);
            self.module_names.insert(identity, name.clone());
        }
        if module
            .body
            .iter()
            .any(|entry| matches!(entry, Entry::Elem(_)))
        {
            return Err(Error::Eval("Invalid property definition".into()));
        }
        let type_namespace = self.module_type_namespace(path);
        let key = Arc::as_ptr(&module.body) as usize;
        if let Some((body, declarations)) = self.parsed_declarations.get(&key)
            && body
                .upgrade()
                .is_some_and(|b| Arc::ptr_eq(&b, &module.body))
        {
            self.module_declarations
                .insert(type_namespace.clone(), Arc::clone(declarations));
        }
        let mut scope = Scope {
            type_namespace: Some(type_namespace),
            ..Scope::default()
        };
        seed_builtins(&mut scope);
        // Evaluated as the base of an amending or extending module, whose
        // reads of this module's bindings are not analyzed here.
        let evaluated_as_base = inherited_scope.is_some();
        if let Some(inherited_scope) = inherited_scope {
            // On a level of their own, so the scope saved for this module
            // does not hold what its amender binds.
            let mut amender = scope.child();
            amender.amender_layer = true;
            for (key, value) in inherited_scope.flatten() {
                amender.set_name(key, value);
            }
            for (key, ty) in inherited_scope.flatten_type_aliases() {
                amender.set_type_alias(key, ty);
            }
            for (key, identity) in inherited_scope.flatten_module_identities() {
                amender.set_module_identity(key, identity);
            }
            scope = amender.child();
        }
        let mut inherited_type_names = HashSet::default();
        let mut inherited_bases = Vec::new();
        let inherited_references = self.inherited_reference_roots(
            module,
            path,
            depth + 1,
            &mut inherited_type_names,
            requested_fields.is_some().then_some(&mut inherited_bases),
        )?;
        // Checks here also resolve the type aliases of the modules this one
        // amends or extends, which may redefine a built-in.
        let inherited_builtins: Vec<&str> = BINDING_BUILTIN_TYPES
            .iter()
            .copied()
            .filter(|name| inherited_type_names.contains(*name))
            .collect();
        let requested_output_fields = requested_fields
            .as_ref()
            .map(|fields| expand_requested_fields(&module.body, fields, &inherited_builtins));
        // A requested member of an amended module reads the members this
        // module gives it, and so what they read, such as an import.
        let requested_analysis_fields = requested_fields
            .as_ref()
            .filter(|_| !inherited_bases.is_empty())
            .map(|fields| {
                expand_requested_fields_through_bases(
                    module,
                    &inherited_bases,
                    fields,
                    &inherited_builtins,
                )
            });
        let mut analysis_entries = analysis_entries_for_requested_fields(
            &module.body,
            requested_analysis_fields
                .as_ref()
                .or(requested_output_fields.as_ref()),
        );
        // What the annotations of a class or type alias read counts as used.
        analysis_entries.extend(self.declaration_annotation_entries(module));
        // A renderer applies the annotations of the module's own properties,
        // whether or not the requested fields reach those properties, so
        // what they name and read counts as used.
        for entry in module.body.iter() {
            if let Entry::Property(prop) = entry {
                for annotation in &prop.annotations {
                    analysis_entries.push(Entry::Elem(annotation_instance(annotation)));
                }
            }
        }
        let mut referenced_imports = referenced_roots(&analysis_entries);
        referenced_imports.extend(inherited_references);
        let import_field_uses = import_field_uses(&analysis_entries);

        let mut inherited_local_paths: Vec<PathBuf> = Vec::new();
        for uri in module.amends.iter().chain(module.extends.iter()) {
            // A relative reference from a module path module is a `modulepath:`
            // URI, which names nothing when no module path directory has it.
            let resolved = self.resolve_relative(path, uri);
            if let Some(uri) = resolved.as_deref().filter(|u| self.is_path_scheme(u)) {
                match self.local_file_path(path, uri) {
                    Ok(found) => inherited_local_paths.push(found),
                    Err(Error::ImportNotFound(_)) => {}
                    Err(error) => return Err(error),
                }
            } else if local_module_path(path, uri).is_some() {
                inherited_local_paths.push(self.local_file_path(path, uri)?);
            }
        }
        let deferred_inherited_imports = self.bind_imports(
            module,
            path,
            depth,
            evaluated_as_base,
            &mut scope,
            &referenced_imports,
            &import_field_uses,
            &inherited_local_paths,
        )?;

        let mut base = ModuleBase::default();
        self.amend_base_module(
            module,
            path,
            depth,
            &mut scope,
            &deferred_inherited_imports,
            &mut base,
        )?;

        self.bind_amended_base_classes(module, path, depth, &mut scope, &mut base)?;

        self.extend_base_module(
            module,
            path,
            depth,
            &mut scope,
            &deferred_inherited_imports,
            &mut base,
        )?;
        let ModuleBase {
            members: base_obj,
            late_properties: mut late_inherited_properties,
            mut super_members,
            super_name,
        } = base;
        self.shadow_inherited_locals(module, path, &mut late_inherited_properties);
        // The scope each inherited typed property's type was declared in.
        let type_sites: HashMap<Name, Scope> = late_inherited_properties
            .iter()
            .filter(|prop| prop.type_ann.is_some())
            .map(|prop| prop.name.clone())
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|name| {
                let site = self.declared_type_site(path, &name)?;
                Some((name, site))
            })
            .collect();

        if (module.amends.is_some() || module.extends.is_some()) && super_members.is_none() {
            super_members = Some(base_obj.clone());
        }
        let super_bound = super_members.is_some();
        if let Some(members) = super_members {
            scope.set("super", Value::Object(Arc::new(members), None));
            if let Some(name) = super_name {
                scope.set(SUPER_MODULE_NAME, Value::String(name.into()));
            }
        }
        // Properties of an amending module are object members. Their modifier
        // applicability is a declaration error, so it must not depend on
        // whether a narrowed import evaluates that property successfully.
        if module.amends.is_some() {
            for entry in module.body.iter() {
                let Entry::Property(prop) = entry else {
                    continue;
                };
                if has_modifier(&prop.modifiers, Modifier::Local) {
                    continue;
                }
                // The amended module is a class: its properties are the only
                // ones an amending module can assign.
                self.check_declared_in_base(
                    module,
                    path,
                    prop,
                    &late_inherited_properties,
                    &base_obj,
                )?;
                if has_modifier(&prop.modifiers, Modifier::Fixed) {
                    return Err(Error::Eval(
                        "Modifier `fixed` is not applicable to object members.".into(),
                    ));
                }
                if has_modifier(&prop.modifiers, Modifier::Const) {
                    return Err(Error::Eval(
                        "Modifier `const` can only be applied to object members that are also `local`."
                            .into(),
                    ));
                }
            }
        }
        // An amending or extending module cannot repeat a non-local
        // property's type annotation. Keep the inherited declaration on its
        // replacement so an untyped `new` is built as that type rather than
        // as a Dynamic object. An amending module's untyped `new` also
        // continues to amend the base property's default. This is the module
        // counterpart of `inherit_property_types` for classes.
        let typed_body = module
            .amends
            .as_ref()
            .or(module.extends.as_ref())
            .and_then(|_| {
                self.inherit_module_property_types(
                    &module.body,
                    &late_inherited_properties,
                    &mut scope,
                    module.amends.is_some(),
                )
            });
        let hidden_body = (module.amends.is_some() || module.extends.is_some())
            .then(|| {
                inherit_hidden(typed_body.as_ref().unwrap_or(&module.body), |name| {
                    declared_hidden(late_inherited_properties.iter().map(|prop| &**prop), name)
                })
            })
            .flatten();
        let body = hidden_body
            .as_ref()
            .or(typed_body.as_ref())
            .unwrap_or(&module.body);
        // These annotations were reconstructed from the amended module, not
        // written in this body. They guide `new` and body evaluation above.
        // A failed check remains attached to its member rather than eagerly
        // rejecting an import that reads a different property, matching Pkl's
        // lazy evaluation of inherited property values. A constraint that
        // cannot yet be evaluated stays lazy too.
        let synthesized_inherited_types: HashSet<&str> = typed_body
            .as_ref()
            .map(|typed| {
                module
                    .body
                    .iter()
                    .zip(typed.iter())
                    .filter_map(|(original, typed)| match (original, typed) {
                        (Entry::Property(original), Entry::Property(typed))
                            if original.type_ann.is_none() && typed.type_ann.is_some() =>
                        {
                            Some(typed.name.as_ref())
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        let requested_eval_fields = requested_output_fields.as_ref().map(|fields| {
            let mut dependency_entries = late_inherited_properties
                .iter()
                .cloned()
                .map(Entry::Property)
                .collect::<Vec<_>>();
            dependency_entries.extend(body.iter().cloned());
            expand_requested_fields(&dependency_entries, fields, &inherited_builtins)
        });

        // A hidden member is declared by the module (or one it extends), so
        // an amendment of this module's value cannot make it render.
        let declarations =
            late_inherited_properties
                .iter()
                .map(|prop| &**prop)
                .chain(body.iter().filter_map(|entry| match entry {
                    Entry::Property(prop) => Some(&**prop),
                    _ => None,
                }));
        let hidden_members: HashSet<Arc<str>> = declarations
            .clone()
            .filter(|prop| declared_hidden(declarations.clone(), &prop.name) == Some(true))
            .map(|prop| prop.name.clone())
            .collect();
        // The value `module` and `this` hold while the module is evaluated
        // is partial: it has no entries to rebuild it from, so one that
        // amends it completes it first (`whole_module`), or rebuilds it from
        // these declarations while the module is open.
        {
            // Its members are composed as the late pass below composes them
            // for a module that amends this one: an inherited member with the
            // body that amends it, and each reading the `local`s as the
            // amended module has them. Its methods are declared too, its
            // `local` ones included: one may come after the member that
            // amends the module.
            let (members, _) = compose_module_members(
                module,
                late_inherited_properties
                    .iter()
                    .map(|prop| (prop, true))
                    .chain(body.iter().filter_map(|entry| match entry {
                        Entry::Property(prop)
                            if prop.is_method
                                || !has_modifier(&prop.modifiers, Modifier::Local) =>
                        {
                            Some((prop, false))
                        }
                        _ => None,
                    })),
                &late_inherited_properties,
                body,
                &scope,
                &type_sites,
                super_bound,
            );
            let declared: Vec<Entry> = members.into_values().map(Entry::Property).collect();
            let locals: Vec<Name> = declarations
                .clone()
                .filter(|prop| !prop.is_method && has_modifier(&prop.modifiers, Modifier::Local))
                .map(|prop| prop.name.clone())
                .collect();
            if let Some(open) = self.open_modules.last_mut() {
                open.declarations = Some(Arc::new(declared));
                open.locals = locals;
            }
            // It is an instance of the module's class, as the finished
            // module is.
            let mut source = match self.module_with_class(&Arc::default(), &scope) {
                Value::Object(_, Some(source)) => Arc::unwrap_or_clone(source),
                _ => Arc::unwrap_or_clone(module_source(&module_display_name(module, path), None)),
            };
            source.module = Some(self.module_identity(module, path));
            source.module_path = Some(Arc::from(path));
            source.hidden_members = hidden_members.clone();
            scope.set(
                MODULE_HIDDEN,
                Value::Object(Arc::default(), Some(Arc::new(source))),
            );
        }

        // Inherited members are visible by name and through `this`/`module`
        // from the start; this module's members join them as they evaluate.
        let mut all_props = Arc::new(base_obj.clone());
        for (k, v) in &base_obj {
            scope.set(k, v.clone());
        }
        let snapshot = module_snapshot(&scope, &all_props);
        scope.set("this", snapshot.clone());
        scope.set("module", snapshot);

        let ModuleMembers {
            class_names,
            mut evaluated,
            failed,
        } = self.eval_module_members(
            module,
            path,
            body,
            depth,
            &mut scope,
            &mut all_props,
            &base_obj,
            &late_inherited_properties,
            &requested_eval_fields,
            &synthesized_inherited_types,
        )?;

        // The planner may evaluate an annotation class or alias after the
        // annotated property. Validate once the final module scope is ready.
        check_module_annotations(module, &scope)?;

        // Assemble the module object in declaration order: inherited members,
        // then classes (exported so they're accessible via dotted paths, e.g.
        // `import "helpers.pkl"` → `helpers.ClassName`), then properties. A
        // failed property that would be rendered fails the module.
        // What the base made of each member this module amends with a body.
        let amended_base_values: HashMap<Name, Value> = body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) if prop.body.is_some() && prop.value.is_none() => {
                    Some((prop.name.clone(), base_obj.get(&*prop.name)?.clone()))
                }
                _ => None,
            })
            .collect();
        let mut out = base_obj;
        let mut poisoned_members = IndexMap::new();
        for entry in body.iter() {
            // A typealias to a class is a module member too, so an importer
            // can write `new Alias.Name {}`.
            let exported = match entry {
                // A `local` class is no member of the module.
                Entry::ClassDef(name, modifiers, ..) if !modifiers.contains(&Modifier::Local) => {
                    Some(name)
                }
                Entry::TypeAlias(name, ..) if class_names.contains(name.as_str()) => Some(name),
                _ => None,
            };
            // A type alias named like an inherited property replaces that
            // member, so rendering the module renders the alias, which Pkl
            // rejects. An inherited class or method is no rendered member.
            if let Entry::TypeAlias(name, ..) = entry
                && out
                    .get(name.as_str())
                    .is_some_and(|value| !value.is_unrendered_member(name, None))
            {
                let module_name = path.file_stem().and_then(|stem| stem.to_str());
                let message = format!(
                    "Cannot render value of type `TypeAlias` as JSON.\nValue: {}#{name}",
                    module_name.unwrap_or_default()
                );
                self.rendered_member_failed = true;
                poisoned_members.insert(
                    nm(name),
                    PoisonedMember {
                        message,
                        rendered: true,
                    },
                );
            }
            if let Some(name) = exported {
                if let Some(value) = scope.get(name) {
                    out.insert(name.as_str().into(), value.clone().declared_as_member(name));
                } else if let Some(message) = failed.get(name.as_str()) {
                    poisoned_members.insert(
                        nm(name),
                        PoisonedMember {
                            message: message.clone(),
                            rendered: false,
                        },
                    );
                }
            }
        }
        for entry in body.iter() {
            let Entry::Property(prop) = entry else {
                continue;
            };
            // Locals participate in failure convergence but are never module
            // members or rendered output.
            if has_modifier(&prop.modifiers, Modifier::Local) {
                continue;
            }
            let rendered = !is_hidden(&prop.modifiers)
                && requested_output_fields
                    .as_ref()
                    .is_none_or(|fields| fields.contains(&prop.name));
            if let Some(message) = failed.get(prop.name.as_ref()) {
                if rendered && depth == 0 {
                    return Err(Error::Eval(message.clone()));
                }
                self.rendered_member_failed |= rendered;
                poisoned_members.insert(
                    prop.name.clone(),
                    PoisonedMember {
                        message: message.clone(),
                        rendered,
                    },
                );
                continue;
            }
            if let Some(value) = evaluated.remove(prop.name.as_ref())
                && rendered
                && (depth > 0 || should_render_property_value(prop, &value))
            {
                out.insert(prop.name.as_ref().into(), value);
            } else if rendered
                && prop.value.is_none()
                && prop.body.is_none()
                && !has_modifier(&prop.modifiers, Modifier::Abstract)
                && !out.contains_key(prop.name.as_ref())
                && scope.get(&prop.name).is_none()
                && prop
                    .type_ann
                    .as_ref()
                    .is_some_and(|ty| type_lacks_default(ty, &scope))
            {
                let message = undefined_property_message(&prop.name);
                self.rendered_member_failed = true;
                self.failed_seen = true;
                poisoned_members.insert(
                    prop.name.clone(),
                    PoisonedMember {
                        message,
                        rendered: true,
                    },
                );
            }
        }

        // Pkl properties are late-bound. Re-evaluate inherited expressions after
        // child overrides have populated the scope (for example `uses` derived
        // from an action module's overridden `action` and `version`).
        let child_property_names: HashSet<&str> = body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) => Some(prop.name.as_ref()),
                _ => None,
            })
            .collect();
        if depth == 0
            && !module_is_abstract(module)
            && let Some(prop) = late_inherited_properties.iter().find(|prop| {
                has_modifier(&prop.modifiers, Modifier::Abstract)
                    && prop.value.is_none()
                    && prop.body.is_none()
                    && !child_property_names.contains(prop.name.as_ref())
            })
        {
            return Err(Error::Eval(format!(
                "abstract property '{}' must be assigned a value in {}",
                prop.name,
                path.display()
            )));
        }
        let child_candidates = body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop)
                    if &*prop.name != "output" && (prop.value.is_some() || prop.body.is_some()) =>
                {
                    Some(prop)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut late_bound_names = late_inherited_properties
            .iter()
            .map(|prop| prop.name.clone())
            .collect::<HashSet<_>>();
        // A body amending an inherited object is late-bound like the inherited
        // expression it amends: the object is rebuilt once overrides settle.
        // A module that is the base of another does not rebuild it: the
        // module amending it does, from every layer, and a chain of them
        // would otherwise rebuild the object once per module.
        let mut reused_values = Vec::new();
        let composed_amendments: Vec<Arc<Property>> = child_candidates
            .iter()
            .filter(|prop| !evaluated_as_base && prop.body.is_some() && prop.value.is_none())
            .filter_map(|prop| {
                let inherited = late_inherited_properties.iter().rfind(|inherited| {
                    inherited.name == prop.name
                        && (inherited.value.is_some() || inherited.body.is_some())
                })?;
                // An expression that reads nothing a module could override
                // made the value the base holds: the body amends that value,
                // so the expression is evaluated once, as in Pkl.
                let reads_overridable = |name: &Name| {
                    names_enclosing_object(name)
                        || &**name == DYNAMIC_SIBLING_REF
                        || late_inherited_properties.iter().any(|p| p.name == *name)
                        || child_candidates.iter().any(|p| p.name == *name)
                };
                let reused = match (&inherited.value, amended_base_values.get(&inherited.name)) {
                    // A module's amendment of the member is rebuilt from its
                    // layers, not from the value it made, and so is a
                    // `Listing` or `Mapping`, whose type arguments check only
                    // the entries its own expression wrote.
                    (Some(expr), Some(value))
                        if !matches!(expr, Expr::Binop(BinOp::Add, _, right)
                            if overlay_body(right).is_some())
                            && !matches!(value, Value::List(_))
                            && !matches!(value, Value::Object(_, Some(source))
                                if source.kind == ObjectKind::Mapping)
                            && !property_reference_names(inherited)
                                .iter()
                                .any(reads_overridable) =>
                    {
                        let binding = format!("{BASE_VALUE}{}", inherited.name);
                        let reused = Arc::new(Property {
                            value: Some(Expr::Ident(binding.clone())),
                            ..(**inherited).clone()
                        });
                        reused_values.push((binding, value.clone()));
                        Some(reused)
                    }
                    _ => None,
                };
                let inherited = reused.as_ref().unwrap_or(inherited);
                let composed = compose_amended_object(
                    inherited,
                    prop,
                    None,
                    type_sites.get(&prop.name),
                    &scope,
                );
                composed.value.is_some().then_some(composed)
            })
            .collect();
        for (binding, value) in reused_values {
            scope.set(&binding, value);
        }
        let mut late_child_properties: Vec<&Property> = Vec::new();
        for composed in &composed_amendments {
            late_bound_names.insert(composed.name.clone());
            late_child_properties.push(composed);
        }
        loop {
            let mut added = false;
            for prop in &child_candidates {
                if late_child_properties
                    .iter()
                    .any(|selected: &&Property| selected.name == prop.name)
                {
                    continue;
                }
                let refs = property_reference_names(prop);
                if refs.iter().any(|name| late_bound_names.contains(name))
                    || (refs.contains(DYNAMIC_SIBLING_REF) && !late_bound_names.is_empty())
                    // A member read through `super` may be late bound too.
                    || (super_bound
                        && !late_bound_names.is_empty()
                        && property_reads_module_super(prop))
                {
                    late_bound_names.insert(prop.name.clone());
                    late_child_properties.push(*prop);
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        let deferred_failures = self.run_late_binding_passes(
            module,
            depth,
            &mut scope,
            &mut all_props,
            &mut out,
            &late_inherited_properties,
            &late_child_properties,
            &child_property_names,
            super_bound,
            &requested_eval_fields,
            &requested_output_fields,
            &synthesized_inherited_types,
        )?;

        if depth == 0 {
            for prop in &late_inherited_properties {
                if let Some(value) = all_props.get(prop.name.as_ref())
                    && !should_render_property_value(prop, value)
                    && !child_property_names.contains(prop.name.as_ref())
                {
                    out.shift_remove(prop.name.as_ref());
                }
            }
        }

        // A declared type names a type, which a glob import's alias or a plain
        // property is not, even when the property has no value. A module that
        // is only amended is checked here too, in the scope it declared the
        // type in.
        for entry in body.iter() {
            if let Entry::Property(prop) = entry
                && !prop.is_method
                // An annotation copied from the parent names what the parent
                // declared, not what this module's scope has under that name.
                && !synthesized_inherited_types.contains(prop.name.as_ref())
                && let Some(ty) = &prop.type_ann
                && let Some(message) = self.unresolved_type(ty, &scope)
                && (message.ends_with("to be a type, but it is not.")
                    // Only a prefix that resolves to a value that is no module: an
                    // import still being loaded (a cycle) is not bound yet.
                    || message
                        .strip_prefix("Cannot find module import `")
                        .and_then(|rest| rest.strip_suffix("`."))
                        .is_some_and(|prefix| {
                            resolve_dotted(&scope, prefix).is_some()
                                // A property declared without a value names no import.
                                || body.iter().any(|e| {
                                    matches!(e, Entry::Property(p) if !p.is_method && &*p.name == prefix)
                                })
                        }))
            {
                return Err(Error::Eval(message));
            }
        }

        // Check declarations only after this module's final scope is complete:
        // constraints and aliases may refer to members declared later.
        if !evaluated_as_base {
            // These are the effective non-local properties after an amendment:
            // an override in this body replaces its inherited declaration.
            // Dependents may themselves be inherited, so error propagation must
            // consider both sets rather than only the child body below.
            let effective_properties = late_inherited_properties
                .iter()
                .map(|prop| prop.as_ref())
                .filter(|prop| !child_property_names.contains(prop.name.as_ref()))
                .chain(body.iter().filter_map(|entry| match entry {
                    Entry::Property(prop) => Some(prop.as_ref()),
                    _ => None,
                }))
                .collect::<Vec<_>>();
            // A declared type names a type, which a glob import's alias or a
            // plain property is not, even when the property has no value.
            // An inherited type may name a base's `local` alias or read one
            // of its `local` members.
            let inherited_type_scope = self.inherited_type_scope(path, &scope);
            let type_scope = inherited_type_scope.as_ref().unwrap_or(&scope);
            let check = OverrideCheck {
                path,
                body,
                inherited: &late_inherited_properties,
                scope: &scope,
                public: &all_props,
                fallback_scope: type_scope,
                depth,
            };
            let mut inherited_type_failures =
                self.inherited_type_failures(&check, &synthesized_inherited_types)?;
            for (name, message) in deferred_failures {
                inherited_type_failures.entry(name).or_insert(message);
            }
            if !late_inherited_properties.is_empty() {
                self.plain_override_type_failures(&check, &mut inherited_type_failures)?;
            }

            // Values are evaluated before these late inherited checks. Carry a
            // constrained member's failure through direct and transitive reads
            // so a dependent output cannot retain a stale value. Probe the
            // expression with failed members hidden rather than relying on a
            // syntactic reference list: an unselected `if` branch, or a
            // caught failed read, must remain usable.
            if !inherited_type_failures.is_empty() {
                self.propagate_inherited_type_failures(
                    &mut inherited_type_failures,
                    body,
                    &scope,
                    &all_props,
                    &late_inherited_properties,
                    &effective_properties,
                    &requested_eval_fields,
                    depth,
                )?;
            }
            for prop in effective_properties {
                if let Some(message) = inherited_type_failures.get(prop.name.as_ref()) {
                    let rendered = !is_hidden(&prop.modifiers)
                        && requested_output_fields
                            .as_ref()
                            .is_none_or(|fields| fields.contains(&prop.name));
                    if rendered && depth == 0 {
                        return Err(Error::Eval(message.clone()));
                    }
                    out.shift_remove(prop.name.as_ref());
                    scope.set_member_poison(&prop.name, Some(message.clone()));
                    self.rendered_member_failed |= rendered;
                    poisoned_members.insert(
                        prop.name.clone(),
                        PoisonedMember {
                            message: message.clone(),
                            rendered,
                        },
                    );
                }
            }
        }

        // A top-level amending or extending module renders data, not the
        // classes it inherited. An imported module keeps those classes so
        // dotted access (for example `child.Person`) remains available, but a
        // property named like an inherited type alias is not a member Pkl
        // renders at any depth.
        // Pkl replaces the property of that name with the alias, and rejects
        // rendering it.
        {
            let own_names: HashSet<&str> = body
                .iter()
                .filter_map(|entry| match entry {
                    Entry::Property(prop) => Some(prop.name.as_ref()),
                    Entry::TypeAlias(name, ..) | Entry::ClassDef(name, ..) => Some(name.as_str()),
                    _ => None,
                })
                .collect();
            let shadowed: Vec<Arc<str>> = out
                .iter()
                .filter(|(name, value)| {
                    inherited_type_names.contains(&***name)
                        && !own_names.contains(&***name)
                        && !value.is_class_member(name, None)
                        && !matches!(value, Value::Lambda(..))
                })
                .map(|(name, _)| Arc::clone(name))
                .collect();
            for name in shadowed {
                let message = format!(
                    "Cannot render value of type `TypeAlias` as JSON.\nValue: {}#{name}",
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or_default()
                );
                self.rendered_member_failed = true;
                poisoned_members.insert(
                    name,
                    PoisonedMember {
                        message,
                        rendered: true,
                    },
                );
            }
        }
        out.retain(|name, value| {
            !inherited_type_names.contains(&**name)
                || (depth > 0 && value.is_class_member(name, None))
        });

        // At the top level (depth 0), strip class definitions and lambdas from
        // the serialized output — they're schema/functions, not data.
        // Imported modules (depth > 0) keep them so dotted access works
        // (e.g., `helpers.ClassName`).
        if depth == 0 {
            for name in &class_names {
                out.shift_remove(name.as_ref());
            }
            out.retain(|_, v| !matches!(v, Value::Lambda(..)));
        }
        if let Some(fields) = &requested_output_fields {
            out.retain(|name, _| fields.contains(&**name));
        }
        // If the module declares any `@Deprecated` properties, attach a
        // minimal ObjectSource carrying just the deprecation map so field
        // access can warn lazily. Modules without @Deprecated keep `None`
        // source to avoid changing amend behavior in the common case.
        // An abstract module also keeps a source, so `new` can reject it.
        let deprecated = collect_deprecated(body);
        let is_abstract = module_is_abstract(module);
        // Properties annotated with a user annotation, which a renderer's
        // `convertPropertyTransformers` may convert.
        let annotated: Vec<(Arc<str>, Vec<crate::parser::Annotation>)> = body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) if !has_modifier(&prop.modifiers, Modifier::Local) => {
                    let annotations: Vec<_> = prop
                        .annotations
                        .iter()
                        .filter(|annotation| {
                            !is_stdlib_annotation(&annotation.name, scope.get(&annotation.name))
                        })
                        .cloned()
                        .collect();
                    (!annotations.is_empty()).then(|| (prop.name.clone(), annotations))
                }
                _ => None,
            })
            .collect();
        // The annotations of the module this one amends or extends apply
        // first, evaluated in that module's own scope.
        let inherited_annotations = self
            .parent_module_key(module, path)
            .and_then(|parent| self.module_scopes.get(&parent))
            .and_then(|base| base.annotations.clone());
        let module_annotations = if annotated.is_empty() {
            inherited_annotations
        } else {
            // The annotations read these names and nothing else of the
            // module's scope.
            let instances: Vec<Entry> = annotated
                .iter()
                .flat_map(|(_, list)| list)
                .map(|annotation| Entry::Elem(annotation_instance(annotation)))
                .collect();
            let names = referenced_roots(&instances);
            let captured = if names.iter().any(|name| names_enclosing_object(name)) {
                super::scope::capture_scope(&scope)
            } else {
                super::scope::capture_scope_names(&scope, names.iter().map(|n| &**n))
            };
            Some(Arc::new(crate::value::ModuleAnnotations {
                properties: annotated,
                scope: captured,
                parent: inherited_annotations,
            }))
        };
        let (effective_late_properties, locals) = compose_module_members(
            module,
            late_inherited_properties
                .iter()
                .map(|prop| (prop, true))
                .chain(body.iter().filter_map(|entry| match entry {
                    Entry::Property(prop)
                        if !has_modifier(&prop.modifiers, Modifier::Local)
                            && &*prop.name != "output" =>
                    {
                        Some((prop, false))
                    }
                    _ => None,
                })),
            &late_inherited_properties,
            body,
            &scope,
            &type_sites,
            super_bound,
        );
        let own_scope = scope.without_amender_layer();
        // An imported module is amended as a class instance is: its members
        // are evaluated again, with their declared types. One evaluated for
        // some of its fields has bound only the imports those read, and one
        // inheriting a module still being evaluated (an import cycle) has
        // none of that module's imports bound, so both keep only their
        // evaluated members.
        let module_entries: Vec<Entry> = if depth == 0
            || requested_output_fields.is_some()
            || self.inherits_unfinished_module(path)
        {
            Vec::new()
        } else {
            let member_names: HashSet<Name> = effective_late_properties
                .keys()
                .cloned()
                .chain(locals.iter().map(|(name, _)| name.clone()))
                .chain(module.body.iter().filter_map(|entry| match entry {
                    Entry::Property(prop) => Some(prop.name.clone()),
                    _ => None,
                }))
                .collect();
            effective_late_properties
                .values()
                .map(|prop| Entry::Property(self.settled_member(prop, &scope, &member_names)))
                .collect()
        };
        // A partial value records the module's path, to find the module
        // whole when it is amended (`whole_module`).
        let partial = depth > 0
            && (requested_output_fields.is_some() || self.inherits_unfinished_module(path));
        // A module value always has a source: it says the value is a
        // module, which an object without one (a `Map`) is not.
        let source = {
            Some(Arc::new(ObjectSource {
                entries: module_entries.into(),
                captured: SourceScope::lazy(&own_scope, Vec::new(), Vec::new()),
                body_members: HashSet::default(),
                hidden_members,
                is_open: true,
                is_abstract,
                type_name: None,
                // An abstract module records its name for the `new` error.
                type_identity: is_abstract.then(|| module_display_name(module, path)),
                parent_type_names: Vec::new(),
                parent_type_identities: Vec::new(),
                entry_scopes: Vec::new(),
                evaluated_properties: Vec::new(),
                elements: Vec::new(),
                mapping_value_types: Vec::new(),
                deprecated,
                declared_as: None,
                poisoned_members: (!poisoned_members.is_empty())
                    .then(|| Arc::new(poisoned_members)),
                module_annotations: module_annotations.clone(),
                kind: ObjectKind::Object,
                is_parsed_json: false,
                module: Some(self.module_identity(module, path)),
                module_path: partial.then(|| Arc::from(path)),
                prototype: None,
            }))
        };
        let type_aliases = own_scope.flatten_type_aliases();
        let alias_definers = self.inherited_alias_definers(module, path, &type_aliases);
        let exported_types = self.exported_types(module, path);
        let local_names = module_local_names(module);
        let own_properties = || {
            module.body.iter().filter_map(|entry| match entry {
                Entry::Property(prop)
                    if !prop.is_method && !has_modifier(&prop.modifiers, Modifier::Local) =>
                {
                    Some(prop)
                }
                _ => None,
            })
        };
        let typed_properties: HashSet<Name> = own_properties()
            .filter(|prop| prop.type_ann.is_some())
            .map(|prop| prop.name.clone())
            .collect();
        let mut overridden_properties: HashSet<Name> = self
            .inherited_bases
            .get(path)
            .and_then(|base| self.module_scopes.get(base))
            .map(|base| base.overridden_properties.clone())
            .unwrap_or_default();
        overridden_properties.extend(
            own_properties()
                .filter(|prop| prop.value.is_some() || prop.body.is_some())
                .filter(|prop| {
                    late_inherited_properties
                        .iter()
                        .any(|inherited| inherited.name == prop.name)
                })
                .map(|prop| prop.name.clone()),
        );
        self.layered_scopes.remove(path);
        let namespace = scope.type_namespace.clone();
        self.constraint_homes.retain(|name, home| {
            matches!(home, AliasHome::Saved(_))
                && Path::new(&**name) != path
                && Some(&**name) != namespace.as_deref()
        });
        // A module's namespace is its canonical path, which need not be the
        // path it was loaded with: record which key it is saved under.
        if let Some(namespace) = &namespace
            && Path::new(namespace) != path
        {
            self.scope_keys
                .insert(namespace.clone(), path.to_path_buf());
        }
        let snapshot = ModuleScopeSnapshot {
            values: Arc::new(own_scope.flatten()),
            type_aliases: Arc::new(type_aliases),
            alias_definers,
            exported_types,
            local_names,
            locals,
            module_identities: own_scope.flatten_module_identities(),
            late_properties: effective_late_properties.into_values().collect(),
            typed_properties,
            overridden_properties,
            annotations: module_annotations.clone(),
        };
        // A narrowed evaluation saves its scope only where no other
        // evaluation of the module saved one: a second narrowed import of a
        // module is evaluated whole (`eval_file_with_requested_fields`), and
        // a whole evaluation replaces what a narrowed one saved.
        if requested_output_fields.is_none() || !self.module_scopes.contains_key(path) {
            self.module_scopes.insert(path.to_path_buf(), snapshot);
        }
        // An imported module whose failed property this output renders fails
        // the output, as rendering that property directly would.
        let module_map = Arc::new(out);
        if depth == 0 {
            self.eval_module_output(module, &module_map, &scope, path, depth)?;
            // A member of a `Listing` or `Mapping` that failed is read by
            // rendering it, which only the value the module renders does.
            if self.failed_seen {
                let module_value = Value::Object(Arc::clone(&module_map), source.clone());
                let (rendered, _) = self.output_value(module_value);
                let renderer = match &self.module_output {
                    Some(Value::Object(output, _)) => output.get("renderer").cloned(),
                    _ => None,
                };
                self.raise_rendered_failure(&rendered, &renderer.unwrap_or_default())?;
            }
            if self.rendered_member_failed
                && let Some(message) = self.unconverted_module_failure(&module_map)
            {
                return Err(Error::Eval(message));
            }
        }
        Ok(Value::Object(module_map, source))
    }

    /// Check the declared types of `body`'s evaluated non-local properties.
    /// Returns the constraint failures of types inherited from the amended
    /// module, which stay attached to their members; any other failure is an
    /// error.
    fn inherited_type_failures(
        &mut self,
        check: &OverrideCheck<'_>,
        synthesized_inherited_types: &HashSet<&str>,
    ) -> Result<IndexMap<Name, String>> {
        let &OverrideCheck {
            body, scope, depth, ..
        } = check;
        let mut inherited_type_failures = IndexMap::new();
        let mut declaring_scopes = DeclaringScopes::default();
        for entry in body.iter() {
            if let Entry::Property(prop) = entry
                && !has_modifier(&prop.modifiers, Modifier::Local)
                && (prop.value.is_some() || prop.body.is_some())
                && prop.type_ann.is_some()
                && scope.is_declared(&prop.name)
                && let Some(value) = scope.get(&prop.name)
            {
                if synthesized_inherited_types.contains(prop.name.as_ref()) {
                    let declared = self.declared_type(check.path, &prop.name);
                    let ty = declared
                        .as_ref()
                        .or(prop.type_ann.as_ref())
                        .expect("checked above");
                    let type_scope = self
                        .declaring_type_scope(check, &prop.name, ty, &mut declaring_scopes)?
                        .unwrap_or(check.fallback_scope);
                    // A body amends what the base made, which may have been
                    // `null`: the `Dynamic` that builds must be of the type.
                    let whole_type = prop.value.is_none();
                    if let Some(message) = self
                        .constraint_failure(value, ty, &prop.name, type_scope, depth, whole_type)?
                    {
                        inherited_type_failures.insert(prop.name.clone(), message);
                    }
                } else {
                    self.check_declared_property_type(prop, value, scope, depth)?;
                }
            }
        }
        Ok(inherited_type_failures)
    }

    /// The failure of `value` against the constraints of `ty`, or `None` when
    /// it passes, `ty` holds no constraint, or its type cannot be checked at
    /// run time. With `whole_type`, a type without constraints is checked too.
    fn constraint_failure(
        &mut self,
        value: &Value,
        ty: &crate::parser::TypeExpr,
        name: &Name,
        scope: &Scope,
        depth: usize,
        whole_type: bool,
    ) -> Result<Option<String>> {
        if !(whole_type || type_has_constraint(ty, scope)) || !type_is_runtime_checkable(ty, scope)
        {
            return Ok(None);
        }
        match self.eval_type_check(value, ty, scope, depth + 1) {
            Ok(true) => Ok(None),
            Ok(false) => Ok(Some(self.type_mismatch_message(
                ty,
                value,
                Some(name),
                scope,
            ))),
            Err(error) => constraint_error_failure(error),
        }
    }

    /// Reject a property an amending module assigns but its base never declared.
    /// Kept out of line: the module evaluator is deeply recursive.
    #[inline(never)]
    fn check_declared_in_base(
        &mut self,
        module: &Module,
        path: &Path,
        prop: &Property,
        late_inherited_properties: &[Arc<Property>],
        base_obj: &ObjectMap,
    ) -> Result<()> {
        if !prop.is_method
            && &*prop.name != "output"
            // An unresolved base also yields no members; only judge a base
            // that declared some.
            && (!late_inherited_properties.is_empty() || !base_obj.is_empty())
            && !base_obj.contains_key(prop.name.as_ref())
            && !late_inherited_properties
                .iter()
                .any(|inherited| inherited.name == prop.name)
            && !self.inherits_stdlib_module(module, path)
        {
            let module_name = self.amended_module_name(module, path);
            return Err(Error::Eval(format!(
                "Cannot find property `{}` in module `{module_name}`.",
                prop.name
            )));
        }
        Ok(())
    }

    /// An amending or extending module assigns plain values to properties the
    /// base module declared with a type, and a module between the two may have
    /// done so for one that no module above replaced. Check each such value
    /// against the inherited type, in the scope of the module that declared
    /// it; the failure stays attached to the member.
    #[inline(never)]
    fn plain_override_type_failures(
        &mut self,
        check: &OverrideCheck<'_>,
        failures: &mut IndexMap<Name, String>,
    ) -> Result<()> {
        let &OverrideCheck {
            path,
            body,
            inherited,
            scope,
            public,
            fallback_scope,
            depth,
        } = check;
        let mut seen: HashSet<&str> = HashSet::default();
        let mut assigned: Vec<(&Name, Value)> = Vec::new();
        for entry in body.iter() {
            let Entry::Property(prop) = entry else {
                continue;
            };
            seen.insert(&prop.name);
            if prop.type_ann.is_some()
                || prop.is_method
                || prop.value.is_none()
                || has_modifier(&prop.modifiers, Modifier::Local)
                || !scope.is_declared(&prop.name)
            {
                continue;
            }
            if let Some(value) = scope.get(&prop.name) {
                assigned.push((&prop.name, value.clone()));
            }
        }
        let overridden = self
            .inherited_bases
            .get(path)
            .and_then(|base| self.module_scopes.get(base))
            .map(|base| base.overridden_properties.clone())
            .unwrap_or_default();
        // A constraint of an inherited member that this module leaves alone
        // is checked again when it reads a member this module redeclares:
        // `lim = 3` over `x: Int(this < lim) = 5`.
        let redeclared: HashSet<&str> = body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) if !has_modifier(&prop.modifiers, Modifier::Local) => {
                    Some(&*prop.name)
                }
                _ => None,
            })
            .collect();
        let members: HashMap<&str, &Property> = inherited
            .iter()
            .map(|parent| (&*parent.name, &**parent))
            .collect();
        for parent in inherited {
            if (overridden.contains(&parent.name)
                || parent
                    .type_ann
                    .as_ref()
                    .is_some_and(|ty| constraint_reads_redeclared(ty, &members, &redeclared)))
                && !seen.contains(&*parent.name)
                && !has_modifier(&parent.modifiers, Modifier::Local)
                && let Some(value) = public.get(&*parent.name)
            {
                assigned.push((&parent.name, value.clone()));
            }
        }
        let mut declaring_scopes = DeclaringScopes::default();
        for (name, value) in assigned {
            let declared = self.declared_type(path, name);
            let Some(ty) = declared.as_ref().or_else(|| {
                inherited.iter().rev().find_map(|parent| {
                    (parent.name == *name && !has_modifier(&parent.modifiers, Modifier::Local))
                        .then_some(parent.type_ann.as_ref())
                        .flatten()
                })
            }) else {
                continue;
            };
            let type_scope = self
                .declaring_type_scope(check, name, ty, &mut declaring_scopes)?
                .unwrap_or(fallback_scope);
            if let Some(message) =
                self.override_type_failure(&value, ty, name, type_scope, depth)?
            {
                failures.insert(name.clone(), message);
            }
        }
        Ok(())
    }

    /// The failure of `value`, which a module assigned to the property `name`,
    /// against the type the property was declared with, checked in `scope`.
    fn override_type_failure(
        &mut self,
        value: &Value,
        ty: &crate::parser::TypeExpr,
        name: &Name,
        scope: &Scope,
        depth: usize,
    ) -> Result<Option<String>> {
        if type_has_constraint(ty, scope) {
            return self.constraint_failure(value, ty, name, scope, depth, false);
        }
        if !type_is_runtime_checkable(ty, scope) {
            return Ok(None);
        }
        match self.eval_type_check(value, ty, scope, depth + 1) {
            Ok(true) => Ok(None),
            Ok(false) => Ok(Some(self.type_mismatch_message(
                ty,
                value,
                Some(name),
                scope,
            ))),
            Err(error) => constraint_error_failure(error),
        }
    }

    /// Add to `inherited_type_failures` every effective property whose
    /// evaluation fails with one of those failures once the failed members are
    /// hidden, until no more fail.
    #[allow(clippy::too_many_arguments)]
    fn propagate_inherited_type_failures(
        &mut self,
        inherited_type_failures: &mut IndexMap<Name, String>,
        body: &Body,
        scope: &Scope,
        all_props: &ObjectMap,
        late_inherited_properties: &[Arc<Property>],
        effective_properties: &[&Property],
        requested_eval_fields: &Option<HashSet<Name>>,
        depth: usize,
    ) -> Result<()> {
        let mut dependency_entries = late_inherited_properties
            .iter()
            .cloned()
            .map(Entry::Property)
            .collect::<Vec<_>>();
        dependency_entries.extend(body.iter().cloned());
        let dependency_plan = module_evaluation_plan(&dependency_entries);
        while !inherited_type_failures.is_empty() {
            // Find every member that can reach a failed member. This
            // follows local helpers transitively. Restricting probes
            // to that closure preserves narrowed evaluation's
            // laziness without leaving a value computed before its
            // inherited type check stale.
            let mut failure_dependents = inherited_type_failures
                .keys()
                .cloned()
                .collect::<HashSet<_>>();
            loop {
                let mut expanded = false;
                for entry in &dependency_entries {
                    let Entry::Property(prop) = entry else {
                        continue;
                    };
                    let refs = property_reference_names(prop);
                    if refs.iter().any(|name| failure_dependents.contains(name))
                        && failure_dependents.insert(prop.name.clone())
                    {
                        expanded = true;
                    }
                }
                if !expanded {
                    break;
                }
            }

            let mut added = false;
            let mut probe_scope = scope.child();
            let mut probe_properties = (*all_props).clone();
            for (name, message) in inherited_type_failures.iter() {
                probe_scope.poison(name.clone(), message.clone());
                probe_scope.set_member_poison(name, Some(message.clone()));
                probe_properties.shift_remove(name.as_ref());
            }
            let probe_snapshot = module_snapshot(scope, &Arc::new(probe_properties));
            probe_scope.set("this", probe_snapshot.clone());
            probe_scope.set("module", probe_snapshot);
            // A local helper can retain an already-computed value,
            // and a method captures its scope when it is built.
            // Rebuild affected locals and lambdas in the probe scope,
            // so they observe the poisoned member rather than the
            // prior successful value.
            for &index in &dependency_plan.order {
                let Entry::Property(prop) = &dependency_entries[index] else {
                    continue;
                };
                if !has_modifier(&prop.modifiers, Modifier::Local)
                    && !matches!(prop.value.as_ref(), Some(Expr::Lambda(..)))
                    || !failure_dependents.contains(&prop.name)
                {
                    continue;
                }
                let Some(value) = &prop.value else {
                    continue;
                };
                match self.eval_expr(value, &probe_scope, depth + 1) {
                    Ok(value) => probe_scope.declare(&prop.name, value),
                    Err(Error::Eval(message)) => {
                        probe_scope.declare_poisoned(prop.name.clone(), message)
                    }
                    Err(error) => return Err(error),
                }
            }
            for prop in effective_properties {
                if has_modifier(&prop.modifiers, Modifier::Local)
                    || inherited_type_failures.contains_key(prop.name.as_ref())
                    || requested_eval_fields
                        .as_ref()
                        .is_some_and(|fields| !fields.contains(&prop.name))
                    || !failure_dependents.contains(&prop.name)
                {
                    continue;
                }
                if let Err(Error::Eval(message)) = self.eval_property(prop, &probe_scope, depth + 1)
                    && inherited_type_failures
                        .values()
                        .any(|failure| failure == &message)
                {
                    inherited_type_failures.insert(prop.name.clone(), message.clone());
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        Ok(())
    }

    /// Evaluate the late-bound properties again until their values settle:
    /// the inherited properties this module does not override, and the
    /// child properties that read a late-bound one. Each pass updates
    /// `scope`, the module's members and its rendered `out`.
    #[allow(clippy::too_many_arguments)]
    fn run_late_binding_passes(
        &mut self,
        module: &Module,
        depth: usize,
        scope: &mut Scope,
        all_props: &mut Arc<ObjectMap>,
        out: &mut ObjectMap,
        late_inherited_properties: &[Arc<Property>],
        late_child_properties: &[&Property],
        child_property_names: &HashSet<&str>,
        super_bound: bool,
        requested_eval_fields: &Option<HashSet<Name>>,
        requested_output_fields: &Option<HashSet<Name>>,
        synthesized_inherited_types: &HashSet<&str>,
    ) -> Result<IndexMap<Name, String>> {
        // A union property with no selected default fails only when read, so
        // it is handed back to poison the member rather than fail the module.
        let mut deferred = IndexMap::new();
        let late_passes = late_inherited_properties.len() + late_child_properties.len();
        // `super` in a base module's property is that module's own base, not
        // this module's: those keep the value the base computed.
        let reads_super = |prop: &Property| {
            super_bound && property_reads_module_super(prop) && !binds_own_super(prop)
        };
        // A pass that reproduces every value, as `settled_eq` compares them,
        // is the last: the next would start from the same state and repeat it.
        //
        // A value that holds an object or a lambda is never reproduced in that
        // sense, since each evaluation makes a new one that captures the
        // scope as it then stands. Such a value can still be the same data,
        // and a pass whose values all are is quiet: it changes nothing a
        // reader can see. It is not necessarily the last. An object or
        // lambda keeps the scope it was made in, so a change reaches a
        // property that reads it through such a capture one pass later for
        // every forward reference on the way, and no value changes while it
        // travels. A property listed before a reader is read as this pass
        // has just evaluated it, one listed after it as the previous pass
        // left it.
        //
        // `forward_reference_chain` finds the longest chain of such forward
        // references. As many quiet passes in a row as that are enough if
        // the model holds, and `QUIET_PASS_MARGIN` more run as slack. The
        // values are what end the loop, and they are the safety net for reads
        // the model misses: a pass that changes the data keeps it running.
        // The loop never runs past `late_passes`.
        //
        // Pass 0 never counts as quiet: it starts from the values the base
        // module computed.
        let chain_memo = std::cell::Cell::new(None);
        let settled_after = || -> usize {
            if let Some(settled_after) = chain_memo.get() {
                return settled_after;
            }
            let late_order: Vec<&Property> = late_inherited_properties
                .iter()
                .map(|prop| &**prop)
                .filter(|prop| {
                    !child_property_names.contains(prop.name.as_ref()) && !reads_super(prop)
                })
                .chain(late_child_properties.iter().copied())
                .collect();
            let settled_after = forward_reference_chain(&late_order) + QUIET_PASS_MARGIN;
            chain_memo.set(Some(settled_after));
            settled_after
        };
        // Quiet passes are counted after pass 0 and the loop breaks before
        // counting at `late_passes`, so at most `late_passes - 1` can be
        // counted. If `settled_after` is not below `late_passes`, no run of
        // quiet passes can end the loop, and telling a quiet pass from a
        // changed one decides nothing: only `settled_eq` can end it. Then
        // `same_data` is not called, which matters for values that capture a
        // large scope.
        let can_stop = || settled_after() < late_passes;
        // The names a changed member of this module reaches: its own members,
        // and the inherited ones that read them, directly or through others.
        // Worked out only when a listing amendment needs it.
        let reaches_child_cell: std::cell::OnceCell<HashSet<Name>> = std::cell::OnceCell::new();
        let reaches_child = || {
            reaches_child_cell.get_or_init(|| {
                let mut reaches: HashSet<Name> = child_property_names
                    .iter()
                    .map(|name| Name::from(&**name))
                    .collect();
                loop {
                    let before = reaches.len();
                    for prop in late_inherited_properties {
                        if !reaches.contains(prop.name.as_ref())
                            && property_reference_names(prop).iter().any(|name| {
                                // A computed read, an object handed to a call,
                                // and a read of the module itself or of the
                                // object around it may reach any member of this
                                // module.
                                &**name == DYNAMIC_SIBLING_REF
                                    || names_enclosing_object(name)
                                    || reaches.contains(name)
                            })
                        {
                            reaches.insert(prop.name.clone());
                        }
                    }
                    if reaches.len() == before {
                        break reaches;
                    }
                }
            })
        };
        // Whether `prop` reads a member this module defines, directly or
        // through an inherited one, or the module itself: what a pass may
        // change and a later pass would see.
        let reads_changing_state = |prop: &Property| {
            property_reference_names(prop).iter().any(|name| {
                &**name == DYNAMIC_SIBLING_REF
                    || reaches_child().contains(name)
                    || names_enclosing_object(name)
            })
        };
        let mut evaluated_unchanging: HashSet<Name> = HashSet::default();
        let mut pass = 0;
        let mut quiet_passes = 0;
        loop {
            #[cfg(test)]
            {
                self.late_passes_run += 1;
            }
            let mut change = Change::None;
            let mut errored = false;
            for prop in late_inherited_properties {
                if child_property_names.contains(prop.name.as_ref()) || reads_super(prop) {
                    continue;
                }
                // An amendment's elements add to the member it amends, which
                // already holds them: evaluating the body again would append
                // them a second time. Only a read of a member this module
                // defines, directly or through an inherited one, can change
                // what the body makes.
                let mut fresh_scope = None;
                if prop.value.is_none()
                    && let Some(body) = &prop.body
                    && entries_add_elements(body)
                    && scope.get(prop.name.as_ref()).is_some()
                {
                    let reads = referenced_roots(body);
                    if !reads
                        .iter()
                        .any(|name| reaches_child().contains(name) || names_enclosing_object(name))
                    {
                        continue;
                    }
                    // The first declaration of the member makes it anew; the
                    // value in scope is what it made before.
                    let first = late_inherited_properties
                        .iter()
                        .find(|other| other.name == prop.name)
                        .is_some_and(|other| std::ptr::eq(&**other, &**prop));
                    if first {
                        fresh_scope = Some(self.declared_amendment_scope(prop, scope, depth));
                    }
                }
                match self.eval_property_with(
                    prop,
                    fresh_scope.as_ref().unwrap_or(scope),
                    depth,
                    true,
                ) {
                    Ok(Some(value)) => {
                        change = change.then(scope.get(&prop.name), &value, can_stop).then(
                            all_props.get(prop.name.as_ref()),
                            &value,
                            can_stop,
                        );
                        scope.set(&prop.name, value.clone());
                        module_props_insert(scope, all_props, prop.name.clone(), value.clone());
                        if !is_hidden(&prop.modifiers)
                            && (depth > 0 || should_render_property_value(prop, &value))
                            && requested_output_fields
                                .as_ref()
                                .is_none_or(|fields| fields.contains(&prop.name))
                        {
                            out.insert(prop.name.as_ref().into(), value);
                        }
                        let snapshot = module_snapshot(scope, all_props);
                        scope.set("this", snapshot.clone());
                        scope.set("module", snapshot);
                    }
                    Ok(None) => {}
                    Err(Error::Eval(message))
                        if pass < late_passes
                            || (module_is_abstract(module)
                                && is_unresolved_template_error(&message)) =>
                    {
                        errored = true;
                    }
                    Err(Error::Eval(message)) if message.ends_with(NO_SELECTED_DEFAULT) => {
                        deferred.insert(prop.name.clone(), message);
                    }
                    Err(error) => return Err(error),
                }
            }
            for prop in late_child_properties {
                if requested_eval_fields
                    .as_ref()
                    .is_some_and(|fields| !fields.contains(&prop.name))
                {
                    continue;
                }
                // A member that reads nothing this module's passes change is
                // what its first evaluation made: evaluating it again would
                // only repeat that work, and make a new object to compare.
                if evaluated_unchanging.contains(prop.name.as_ref()) {
                    continue;
                }
                // A body that adds elements amends the base's member, not what
                // an earlier pass made of it, which already holds them.
                let base_scope = prop
                    .value
                    .is_none()
                    .then(|| base_amendment_scope(prop, scope))
                    .flatten();
                let eval_scope = base_scope.as_ref().unwrap_or(scope);
                // What it reads through `super` is the base's member as this
                // module's members late bind it.
                let super_scope = super_bound
                    .then(|| property_reads_module_super(prop))
                    .filter(|reads| *reads)
                    .and_then(|_| match scope.get("super") {
                        Some(Value::Object(members, source)) => {
                            let mut members = (**members).clone();
                            for (name, value) in members.iter_mut() {
                                if !child_property_names.contains(name.as_ref())
                                    && !matches!(value, Value::Lambda(..))
                                    && let Some(current) = all_props.get(name.as_ref())
                                {
                                    *value = current.clone();
                                }
                            }
                            let mut overlay = eval_scope.clone();
                            overlay.set("super", Value::Object(Arc::new(members), source.clone()));
                            Some(overlay)
                        }
                        _ => None,
                    });
                match self
                    .eval_property_with(
                        prop,
                        super_scope.as_ref().unwrap_or(eval_scope),
                        depth,
                        true,
                    )
                    .and_then(|value| {
                        if synthesized_inherited_types.contains(prop.name.as_ref())
                            && let (Some(value), Some(ty)) = (&value, &prop.type_ann)
                        {
                            self.check_inherited_mapping_value_types(value, ty, scope, depth)?;
                        }
                        Ok(value)
                    }) {
                    Ok(Some(value)) => {
                        if !reads_changing_state(prop) {
                            evaluated_unchanging.insert(prop.name.clone());
                        }
                        change = change.then(scope.get(&prop.name), &value, can_stop);
                        scope.set(&prop.name, value.clone());
                        if has_modifier(&prop.modifiers, Modifier::Local) {
                            continue;
                        }
                        change = change.then(all_props.get(prop.name.as_ref()), &value, can_stop);
                        module_props_insert(scope, all_props, prop.name.clone(), value.clone());
                        if !is_hidden(&prop.modifiers)
                            && (depth > 0 || should_render_property_value(prop, &value))
                            && requested_output_fields
                                .as_ref()
                                .is_none_or(|fields| fields.contains(&prop.name))
                        {
                            out.insert(prop.name.as_ref().into(), value);
                        }
                        let snapshot = module_snapshot(scope, all_props);
                        scope.set("this", snapshot.clone());
                        scope.set("module", snapshot);
                    }
                    Ok(None) => {}
                    Err(Error::Eval(message))
                        if pass < late_passes
                            || (module_is_abstract(module)
                                && is_unresolved_template_error(&message)) =>
                    {
                        errored = true;
                    }
                    Err(Error::Eval(message)) if message.ends_with(NO_SELECTED_DEFAULT) => {
                        deferred.insert(prop.name.clone(), message);
                    }
                    Err(error) => return Err(error),
                }
            }
            if pass >= late_passes {
                break;
            }
            let settled = match change {
                Change::None => true,
                Change::Data => {
                    quiet_passes = 0;
                    false
                }
                Change::Capture => {
                    if pass > 0 {
                        quiet_passes += 1;
                    }
                    quiet_passes >= settled_after()
                }
            };
            if !settled {
                pass += 1;
            } else if errored {
                // Errors are only reported on the last pass, so a settled
                // pass that still failed goes straight there.
                pass = late_passes;
            } else {
                break;
            }
        }
        Ok(deferred)
    }

    /// The scope an inherited body that adds elements is evaluated in anew:
    /// `scope` without the member, which the body would otherwise amend a
    /// second time, or with its declared type's default in its place.
    #[inline(never)]
    fn declared_amendment_scope(&mut self, prop: &Property, scope: &Scope, depth: usize) -> Scope {
        let mut fresh = scope.clone();
        Arc::make_mut(&mut fresh.vars).shift_remove(prop.name.as_ref());
        if prop.type_ann.is_some() {
            let declared = Property {
                body: None,
                ..prop.clone()
            };
            if let Ok(Some(default)) = self.eval_property_with(&declared, &fresh, depth, false) {
                fresh.set(&prop.name, default);
            }
        }
        fresh
    }

    /// The child of `scope` that reads a base module's saved `local` members.
    pub(super) fn template_scope(
        &mut self,
        locals: &LocalBindings,
        scope: &Scope,
        depth: usize,
    ) -> Result<Scope> {
        let mut template_scope = scope.child();
        let mut bound_types = Arc::new(LocalTypes::default());
        for (name, binding) in locals.0.iter() {
            let late = match binding {
                LocalBinding::Value(value) => {
                    template_scope.set(name, value.clone());
                    continue;
                }
                LocalBinding::Late(late) => late,
                LocalBinding::Restore => {
                    if let Some(value) = scope.get(name) {
                        template_scope.set(name, value.clone());
                    }
                    continue;
                }
            };
            let Some(expr) = &late.prop.value else {
                continue;
            };
            // The base's `local` types are no members of the module that binds
            // this, so the local brings the ones it names.
            if !Arc::ptr_eq(&late.types, &bound_types) {
                for (alias, ty) in late.types.aliases.iter() {
                    template_scope.set_type_alias(Arc::clone(alias), Arc::clone(ty));
                }
                for (key, value) in late.types.values.iter() {
                    template_scope.set(key, value.clone());
                }
                bound_types = Arc::clone(&late.types);
            }
            // What it came to for the values it reads is what it is again.
            let inputs: Option<LateInputs> = late.reads.as_ref().map(|reads| {
                reads
                    .iter()
                    .filter_map(|read| Some((read.clone(), template_scope.get(read)?.clone())))
                    .collect()
            });
            if let Some(value) = inputs.as_ref().and_then(|inputs| late.recall(inputs)) {
                template_scope.set(name, value);
                continue;
            }
            let result = if &**name == SETTLED {
                self.eval_property_value(&late.prop, expr, &template_scope, depth + 1)
            } else {
                self.eval_local_value(&late.prop, expr, &template_scope, depth + 1)
            };
            // A failure surfaces only where the member is read.
            match result {
                Ok(value) => {
                    if let Some(inputs) = inputs {
                        late.remember(inputs, value.clone());
                    }
                    template_scope.set(name, value);
                }
                Err(Error::Eval(message)) => template_scope.poison(name.clone(), message),
                Err(error) => return Err(error),
            }
        }
        Ok(template_scope)
    }

    /// Evaluate locals, classes, type aliases and properties in dependency
    /// order, so a member can read one declared after it. A member that
    /// fails is poisoned rather than failing the module: as in Pkl, the
    /// error surfaces only where the member is used (or rendered).
    #[allow(clippy::too_many_arguments)]
    fn eval_module_members<'b>(
        &mut self,
        module: &Module,
        path: &Path,
        body: &'b Body,
        depth: usize,
        scope: &mut Scope,
        all_props: &mut Arc<ObjectMap>,
        base_obj: &ObjectMap,
        late_inherited_properties: &[Arc<Property>],
        requested_eval_fields: &Option<HashSet<Name>>,
        synthesized_inherited_types: &HashSet<&str>,
    ) -> Result<ModuleMembers<'b>> {
        // Evaluate locals, classes, type aliases and properties in dependency
        // order, so a member can read one declared after it. A member that
        // fails is poisoned rather than failing the module: as in Pkl, the
        // error surfaces only where the member is used (or rendered, below).
        let mut class_names: std::collections::HashSet<Name> = std::collections::HashSet::default();
        let mut evaluated: HashMap<&str, Value> = HashMap::default();
        let mut failed: HashMap<&str, String> = HashMap::default();
        let mut failed_indices: HashSet<usize> = HashSet::default();
        let plan = Arc::clone(
            &self
                .plan_cache
                .entry(Arc::as_ptr(body) as usize)
                .or_insert_with(|| (Arc::clone(body), Arc::new(module_evaluation_plan(body))))
                .1,
        );
        // The lambda bodies are keyed by address. `plan_cache` holds the
        // module body for the evaluator's lifetime, so the addresses stay
        // valid and cannot be reused by another allocation.
        for (body, message) in &module.deferred_const_violations {
            self.deferred_const.insert(
                Arc::as_ptr(body) as usize,
                (Arc::clone(body), Arc::from(message.as_str())),
            );
        }
        let mut todo = plan.order.clone();
        // A member can fail because it read another before that one could be
        // evaluated: through a dynamic `module[key]`, which the order can't
        // account for. Members that failed are evaluated again, along with
        // the members that read them, until a pass changes nothing.
        let mut previous_failures: Option<HashMap<&str, String>> = None;
        for _ in 0..=plan.order.len() {
            for index in todo {
                let entry = &body[index];
                if let Some(name) = module_member_name(entry) {
                    failed.remove(name);
                    failed_indices.remove(&index);
                }
                match entry {
                    Entry::Property(prop)
                        if has_modifier(&prop.modifiers, Modifier::Local)
                            && prop.value.is_some() =>
                    {
                        let value_expr = prop.value.as_ref().unwrap();
                        let evaluated = self.eval_local_value(prop, value_expr, scope, depth);
                        match evaluated {
                            Ok(val) => scope.declare(&prop.name, val),
                            Err(Error::Eval(message)) => {
                                scope.declare_poisoned(prop.name.clone(), message.clone());
                                failed.insert(&prop.name, message);
                                failed_indices.insert(index);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Entry::ClassDef(name, class_mods, parent, body) => {
                        class_names.insert(nm(name));
                        // Reject invalid inheritance eagerly using the same
                        // structural validation as `eval_class_def`. Other
                        // evaluation errors can depend on members declared
                        // later in the module and remain retryable.
                        if let Some(parent_name) = parent.as_deref() {
                            let (parent_name, from) = supertype_through_aliases(scope, parent_name);
                            let parent_val = resolve_dotted(from, parent_name);
                            check_supertype(scope, name, parent_name, parent_val.as_ref())?;
                        }
                        match self.eval_class_def(
                            name,
                            class_mods,
                            parent.as_deref(),
                            body,
                            scope,
                            depth,
                        ) {
                            Ok(defaults) => {
                                scope.set_member_poison(name, None);
                                scope.declare(name, defaults.clone());
                                self.register_reference_class(&defaults);
                                // The live `this`/`module` hold the class as a
                                // declared member too, so rendering them skips it.
                                // A `local` class is no member of the module.
                                if !class_mods.contains(&Modifier::Local) {
                                    module_props_insert(
                                        scope,
                                        all_props,
                                        name.clone(),
                                        defaults.declared_as_member(name),
                                    );
                                    let snapshot = module_snapshot(scope, all_props);
                                    scope.set("this", snapshot.clone());
                                    scope.set("module", snapshot);
                                }
                            }
                            Err(Error::Eval(message)) => {
                                scope.set_member_poison(name, Some(message.clone()));
                                scope.declare_poisoned(name.clone(), message.clone());
                                if !class_mods.contains(&Modifier::Local) {
                                    let rendered = !is_hidden(class_mods);
                                    scope.record_this_failure(name, &message, rendered);
                                }
                                failed.insert(name, message);
                                failed_indices.insert(index);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Entry::TypeAlias(name, ty, generic) => {
                        self.eval_type_alias(name, ty, generic.as_ref(), scope);
                        // A non-local alias to a class is a module member, like
                        // the class, and its value is schema, not data. An
                        // inherited property of the same name stays data.
                        if !module.local_type_aliases.contains(name)
                            && !base_obj.contains_key(name.as_str())
                            && matches!(
                                scope.get(name),
                                Some(Value::Object(_, Some(source)))
                                    if source.kind == ObjectKind::Class
                            )
                        {
                            class_names.insert(nm(name));
                        }
                    }
                    Entry::Property(prop) => {
                        let mods = &prop.modifiers;
                        if has_modifier(mods, Modifier::Local) {
                            continue;
                        }
                        // Extract renderer converters from the `output` block AST,
                        // then skip it (it's not included in the output).
                        // Clear any base-inherited converters so child overrides take precedence.
                        if &*prop.name == "output" {
                            if depth == 0 {
                                self.output_props.push(Arc::clone(prop));
                                self.extract_converters_from_ast(prop, scope, depth);
                            }
                            continue;
                        }
                        if let Some(fields) = &requested_eval_fields
                            && !fields.contains(&prop.name)
                        {
                            continue;
                        }
                        // abstract/external properties must have a value (or be overridden)
                        if (has_modifier(mods, Modifier::Abstract)
                            || has_modifier(mods, Modifier::External))
                            && prop.value.is_none()
                            && prop.body.is_none()
                        {
                            if let Some(v) = base_obj.get(prop.name.as_ref()) {
                                // Satisfied by base — add to scope so other properties can reference it
                                scope.set(&prop.name, v.clone());
                            } else if has_modifier(mods, Modifier::External) {
                                return Err(Error::Eval(format!(
                                    "external property '{}' must be assigned a value in {}",
                                    prop.name,
                                    path.display()
                                )));
                            } else if depth == 0 && !module_is_abstract(module) {
                                return Err(Error::Eval(format!(
                                    "abstract property '{}' must be assigned a value in {}",
                                    prop.name,
                                    path.display()
                                )));
                            }
                            continue;
                        }
                        let mut property_result = self
                            .eval_property_with(prop, scope, depth, true)
                            .and_then(|value| {
                                if synthesized_inherited_types.contains(prop.name.as_ref())
                                    && let (Some(value), Some(ty)) = (&value, &prop.type_ann)
                                {
                                    self.check_inherited_mapping_value_types(
                                        value, ty, scope, depth,
                                    )?;
                                }
                                Ok(value)
                            });
                        // A member that reads its own members through the
                        // module (`foo.b`, `module.foo.b`) needs `foo` to exist
                        // while it is built: give it the members that do not
                        // read it, then build it in full.
                        if matches!(&property_result, Err(Error::Eval(message))
                            if message.starts_with("Cannot find property"))
                            && let Some(partial) =
                                self.partial_self_reading_member(prop, scope, depth)
                        {
                            scope.declare(&prop.name, partial.clone());
                            module_props_insert(scope, all_props, prop.name.clone(), partial);
                            let snapshot = module_snapshot(scope, all_props);
                            scope.set("this", snapshot.clone());
                            scope.set("module", snapshot);
                            property_result = self.eval_property_with(prop, scope, depth, true);
                        }
                        let val = match property_result {
                            Ok(value) => value,
                            // Module properties are late-bound. Keep an unresolved
                            // template expression deferred until a consumer actually
                            // requires it; poisoned locals still surface that error.
                            Err(Error::Eval(message))
                                if is_unresolved_template_error(&message)
                                    && (module_is_abstract(module)
                                        || property_reference_names(prop).iter().any(|name| {
                                            late_inherited_properties
                                                .iter()
                                                .any(|inherited| inherited.name == *name)
                                        })) =>
                            {
                                None
                            }
                            Err(Error::Eval(message)) => {
                                scope.declare_poisoned(prop.name.clone(), message.clone());
                                if !has_modifier(&prop.modifiers, Modifier::Local) {
                                    let rendered = !is_hidden(&prop.modifiers);
                                    scope.record_this_failure(&prop.name, &message, rendered);
                                }
                                failed.insert(&prop.name, message);
                                failed_indices.insert(index);
                                continue;
                            }
                            Err(error) => return Err(error),
                        };
                        if let Some(v) = val {
                            if let Some(message) = late_inherited_properties
                                .iter()
                                .filter(|inherited| inherited.name == prop.name)
                                .find_map(|inherited| immutable_member_error(prop, inherited))
                            {
                                return Err(Error::Eval(message));
                            }
                            // Always add to scope so other properties can reference it
                            scope.declare(&prop.name, v.clone());
                            // Track in all_props (including hidden) for `this`/`module`
                            module_props_insert(scope, all_props, prop.name.clone(), v.clone());
                            // Update `this` and `module` with all properties (including hidden)
                            let snapshot = module_snapshot(scope, all_props);
                            scope.set("this", snapshot.clone());
                            scope.set("module", snapshot);
                            evaluated.insert(&prop.name, v);
                        }
                    }
                    _ => {}
                }
            }
            if failed_indices.is_empty() || previous_failures.as_ref() == Some(&failed) {
                break;
            }
            previous_failures = Some(failed.clone());
            todo = plan.affected_by(&failed_indices);
        }
        Ok(ModuleMembers {
            class_names,
            evaluated,
            failed,
        })
    }

    /// Load the module `module` amends, whose members are this module's
    /// starting values.
    fn amend_base_module(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        scope: &mut Scope,
        deferred_inherited_imports: &[(String, PathBuf)],
        base: &mut ModuleBase,
    ) -> Result<()> {
        let ModuleBase {
            members: base_obj,
            late_properties: late_inherited_properties,
            super_members,
            super_name: _,
        } = base;
        if let Some(amends_uri) = &module.amends {
            // A relative amends inside a remote module resolves against that URL.
            let resolved_amends = self.resolve_relative(path, amends_uri);
            let uri: &str = resolved_amends.as_deref().unwrap_or(amends_uri);
            if uri.starts_with("https://") || uri.starts_with("http://") {
                // HTTP amends
                self.check_not_self(module, path, Path::new(uri), "amend")?;
                let source = self.fetch_source(uri)?;
                let tokens = lexer::lex_named(&source, uri)?;
                let base_module = self.parse_registered(&tokens, &source, uri)?;
                let base_val = self.eval_module_with_scope(
                    &base_module,
                    Path::new(uri),
                    depth + 1,
                    Some(scope.clone()),
                    None,
                )?;
                self.layer_inherited_scope(module, path, Path::new(uri), scope);
                late_inherited_properties.extend(self.inherited_late_properties(Path::new(uri)));
                if let Value::Object(m, _) = base_val {
                    *base_obj = (*m).clone();
                }
                *super_members = Some(self.module_super_members(Path::new(uri), base_obj, false));
            } else if uri.starts_with("package://") {
                self.check_module_allowed(uri)?;
                let pkg = self.resolve_package(uri)?;
                self.note_package_base(uri, &pkg);
                if let PackageSource::Zip(zip_url, entry) = &pkg {
                    #[cfg(feature = "package-zip")]
                    {
                        let pkg_dir = self.extract_package_zip(zip_url)?;
                        let local_path = pkg_dir.join(entry);
                        self.check_not_self(module, path, &local_path, "amend")?;
                        let source = self.read_to_string_io(&local_path)?;
                        let name = local_path.display().to_string();
                        let tokens = lexer::lex_named(&source, &name)?;
                        let base_module = self.parse_registered(&tokens, &source, &name)?;
                        let base_val = self.eval_module_with_scope(
                            &base_module,
                            &local_path,
                            depth + 1,
                            Some(scope.clone()),
                            None,
                        )?;
                        self.layer_inherited_scope(module, path, &local_path, scope);
                        late_inherited_properties
                            .extend(self.inherited_late_properties(&local_path));
                        if let Value::Object(m, _) = base_val {
                            *base_obj = (*m).clone();
                        }
                        *super_members =
                            Some(self.module_super_members(&local_path, base_obj, false));
                    }
                    #[cfg(not(feature = "package-zip"))]
                    {
                        let _ = entry;
                        return Err(Error::Unsupported(format!(
                            "package zip imports require pklr's 'package-zip' feature: {zip_url}"
                        )));
                    }
                } else if let PackageSource::Direct { url, root } = &pkg {
                    self.check_not_self(module, path, Path::new(url.as_str()), "amend")?;
                    let source = self.fetch_direct_package_source(url, root)?;
                    let tokens = lexer::lex_named(&source, url)?;
                    let base_module = self.parse_registered(&tokens, &source, url)?;
                    let base_val = self.eval_module_with_scope(
                        &base_module,
                        Path::new(url.as_str()),
                        depth + 1,
                        Some(scope.clone()),
                        None,
                    )?;
                    self.layer_inherited_scope(module, path, Path::new(url.as_str()), scope);
                    late_inherited_properties
                        .extend(self.inherited_late_properties(Path::new(url.as_str())));
                    if let Value::Object(m, _) = base_val {
                        *base_obj = (*m).clone();
                    }
                    *super_members =
                        Some(self.module_super_members(Path::new(url.as_str()), base_obj, false));
                }
            } else if uri == "pkl:test" {
                inherit_stdlib_module("test", base_obj, scope);
            } else if !uri.starts_with("pkl:")
                && (!uri.contains("://") || uri.starts_with("file://"))
            {
                let amends_path = self.local_file_path(path, uri)?;
                if self.path_exists_io(&amends_path)? {
                    self.check_not_self(module, path, &amends_path, "amend")?;
                    let base_val =
                        self.eval_file_with_scope(&amends_path, depth + 1, Some(scope.clone()))?;
                    self.layer_inherited_scope(module, path, &amends_path, scope);
                    late_inherited_properties.extend(self.inherited_late_properties(&amends_path));
                    if let Value::Object(m, _) = &base_val {
                        self.bind_deferred_inherited_imports(
                            deferred_inherited_imports,
                            &amends_path,
                            &base_val,
                            scope,
                        )?;
                        *base_obj = (**m).clone();
                    }
                    *super_members = Some(self.module_super_members(&amends_path, base_obj, false));
                } else {
                    self.check_import_allowed(uri, &amends_path)?;
                    return Err(Error::ImportNotFound(amends_path.display().to_string()));
                }
            }
        }
        Ok(())
    }

    /// Bind the classes of the module `module` amends, which its evaluated
    /// value omits, and collect its non-local properties as late-bound.
    fn bind_amended_base_classes(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        scope: &mut Scope,
        base: &mut ModuleBase,
    ) -> Result<()> {
        let ModuleBase {
            members: base_obj,
            late_properties: late_inherited_properties,
            super_members: _,
            super_name: _,
        } = base;
        // Inject class definitions from amends base into scope so the amending
        // module can reference them (e.g., `new Step { ... }`).
        // We re-parse the base module to find ClassDef entries, then evaluate
        // them directly (similar to extends handling), because eval_module strips
        // class definitions from its return value.
        // Also remove inherited class definitions from base_obj so they don't
        // appear in the amending module's data output.
        if let Some(amends_uri) = &module.amends {
            let resolved_amends = self.resolve_relative(path, amends_uri);
            let uri: &str = resolved_amends.as_deref().unwrap_or(amends_uri);
            if let Some((base_module, source_path)) = self.load_parsed_module(uri, path)? {
                let mut base_scope = scope.clone();
                base_scope.type_namespace =
                    Some(self.module_type_namespace(Path::new(&source_path)));
                self.bind_module_locals(Path::new(&source_path), &mut base_scope);
                for entry in base_module.body.iter() {
                    // A `local` class stays in the module that declares it.
                    if let Entry::ClassDef(name, class_mods, parent, body) = entry
                        && !class_mods.contains(&Modifier::Local)
                    {
                        let defaults = self.eval_class_def(
                            name,
                            class_mods,
                            parent.as_deref(),
                            body,
                            &base_scope,
                            depth,
                        )?;
                        scope.set(name, defaults.clone());
                        if depth == 0 {
                            base_obj.shift_remove(name.as_str());
                        } else {
                            base_obj.insert(
                                name.as_str().into(),
                                defaults.clone().declared_as_member(name),
                            );
                        }
                    }
                    // Extract converters from the base module's output block
                    // (the amending module inherits them; child overrides if present).
                    if let Entry::Property(prop) = entry
                        && &*prop.name == "output"
                        && depth == 0
                    {
                        self.extract_converters_from_ast(prop, scope, depth);
                    }
                    if let Entry::Property(prop) = entry
                        && !has_modifier(&prop.modifiers, Modifier::Local)
                        && &*prop.name != "output"
                        && !self
                            .inherited_late_properties(Path::new(&source_path))
                            .iter()
                            .any(|known| known.name == prop.name)
                    {
                        push_base_property(late_inherited_properties, prop);
                    }
                }
            }
            // Functions inherited from the base stay members, so `module.f`
            // and `this.f` reach them. They are dropped when the module is
            // rendered (see the end of this function).
        }
        Ok(())
    }

    /// Inherit the members, scope and late-bound properties of the module
    /// `module` extends.
    fn extend_base_module(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        scope: &mut Scope,
        deferred_inherited_imports: &[(String, PathBuf)],
        base: &mut ModuleBase,
    ) -> Result<()> {
        let ModuleBase {
            members: base_obj,
            late_properties: late_inherited_properties,
            super_members,
            super_name,
        } = base;
        // Process extends: load base module, inherit all members and scope
        if let Some(extends_uri) = &module.extends {
            // A relative extends inside a remote module resolves against that URL.
            let resolved_extends = self.resolve_relative(path, extends_uri);
            let uri: &str = resolved_extends.as_deref().unwrap_or(extends_uri);
            if uri == "pkl:test" {
                inherit_stdlib_module("test", base_obj, scope);
                *super_members = Some(base_obj.clone());
            }
            if !uri.contains("://") || uri.starts_with("file://") {
                let extends_path = self.local_file_path(path, uri)?;
                if self.path_exists_io(&extends_path)? {
                    self.check_not_self(module, path, &extends_path, "extend")?;
                    let base_module = self.parse_file(&extends_path)?;
                    if base_module.amends.is_some() {
                        return Err(Error::Eval(format!(
                            "Module `{}` cannot be extended or used as type because it amends another module.",
                            self.amended_module_name(&base_module, &extends_path)
                        )));
                    }
                    let ext_val =
                        self.eval_file_with_scope(&extends_path, depth + 1, Some(scope.clone()))?;
                    self.layer_inherited_scope(module, path, &extends_path, scope);
                    late_inherited_properties.extend(self.inherited_late_properties(&extends_path));
                    let name = extends_path.display().to_string();
                    let source = self.read_to_string_io(&extends_path)?;
                    let tokens = lexer::lex_named(&source, &name)?;
                    let ext_module = self.parse_registered(&tokens, &source, &name)?;
                    if !ext_module.annotations.iter().any(|annotation| {
                        matches!(
                            annotation.name.as_str(),
                            "pklr:module:Open" | "pklr:module:Abstract"
                        )
                    }) {
                        return Err(Error::Eval(format!(
                            "Cannot extend non-open module `{}`.",
                            extends_path
                                .file_stem()
                                .unwrap_or_default()
                                .to_string_lossy()
                        )));
                    }
                    if let Value::Object(m, _) = &ext_val {
                        self.bind_deferred_inherited_imports(
                            deferred_inherited_imports,
                            &extends_path,
                            &ext_val,
                            scope,
                        )?;
                        *base_obj = (**m).clone();
                    }
                    let mut base_scope = scope.clone();
                    base_scope.type_namespace = Some(self.module_type_namespace(&extends_path));
                    self.bind_module_locals(&extends_path, &mut base_scope);
                    // Also evaluate the base module's scope (classes, locals) into our scope
                    // by re-processing its body entries
                    for entry in ext_module.body.iter() {
                        match entry {
                            // A `local` class stays in the module that declares it.
                            Entry::ClassDef(_, cls_mods, ..)
                                if cls_mods.contains(&Modifier::Local) => {}
                            Entry::ClassDef(cls_name, cls_mods, parent, body) => {
                                let defaults = self.eval_class_def(
                                    cls_name,
                                    cls_mods,
                                    parent.as_deref(),
                                    body,
                                    &base_scope,
                                    depth,
                                )?;
                                scope.set(cls_name, defaults.clone());
                                if depth == 0 {
                                    base_obj.shift_remove(cls_name.as_str());
                                } else {
                                    base_obj.insert(
                                        cls_name.as_str().into(),
                                        defaults.clone().declared_as_member(cls_name),
                                    );
                                }
                            }
                            // A `local` type alias stays in the module that declares it.
                            Entry::TypeAlias(name, ty, generic)
                                if !ext_module.local_type_aliases.contains(name) =>
                            {
                                self.eval_type_alias(name, ty, generic.as_ref(), scope);
                            }
                            Entry::Property(prop) if &*prop.name == "output" && depth == 0 => {
                                self.extract_converters_from_ast(prop, scope, depth);
                            }
                            Entry::Property(prop)
                                if !has_modifier(&prop.modifiers, Modifier::Local)
                                    && &*prop.name != "output" =>
                            {
                                push_base_property(late_inherited_properties, prop);
                                if let Ok(Some(value)) = self.eval_property(prop, scope, depth) {
                                    scope.set(&prop.name, value);
                                }
                            }
                            _ => {}
                        }
                    }
                    *super_members = Some(self.module_super_members(&extends_path, base_obj, true));
                    *super_name = Some(module_display_name(&base_module, &extends_path));
                } else if !uri.starts_with("pkl:") {
                    self.check_import_allowed(uri, &extends_path)?;
                    return Err(Error::ImportNotFound(extends_path.display().to_string()));
                }
            } else if uri.starts_with("https://") || uri.starts_with("http://") {
                self.check_not_self(module, path, Path::new(uri), "extend")?;
                let source = self.fetch_source(uri)?;
                let tokens = lexer::lex_named(&source, uri)?;
                let ext_module = self.parse_registered(&tokens, &source, uri)?;
                if ext_module.amends.is_some() {
                    return Err(Error::Eval(format!(
                        "Module `{}` cannot be extended or used as type because it amends another module.",
                        self.amended_module_name(&ext_module, Path::new(uri))
                    )));
                }
                if !ext_module.annotations.iter().any(|annotation| {
                    matches!(
                        annotation.name.as_str(),
                        "pklr:module:Open" | "pklr:module:Abstract"
                    )
                }) {
                    return Err(Error::Eval(format!(
                        "Cannot extend non-open module `{}`.",
                        Path::new(uri)
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                    )));
                }
                let ext_val = self.eval_module_with_scope(
                    &ext_module,
                    Path::new(uri),
                    depth + 1,
                    Some(scope.clone()),
                    None,
                )?;
                self.layer_inherited_scope(module, path, Path::new(uri), scope);
                late_inherited_properties.extend(self.inherited_late_properties(Path::new(uri)));
                if let Value::Object(m, _) = ext_val {
                    *base_obj = (*m).clone();
                }
                let mut base_scope = scope.clone();
                base_scope.type_namespace = Some(self.module_type_namespace(Path::new(uri)));
                self.bind_module_locals(Path::new(uri), &mut base_scope);
                // Inject class definitions from HTTP base into scope
                for entry in ext_module.body.iter() {
                    // A `local` class stays in the module that declares it.
                    if let Entry::ClassDef(cls_name, cls_mods, parent, body) = entry
                        && !cls_mods.contains(&Modifier::Local)
                    {
                        let defaults = self.eval_class_def(
                            cls_name,
                            cls_mods,
                            parent.as_deref(),
                            body,
                            &base_scope,
                            depth,
                        )?;
                        scope.set(cls_name, defaults.clone());
                        if depth == 0 {
                            base_obj.shift_remove(cls_name.as_str());
                        } else {
                            base_obj.insert(
                                cls_name.as_str().into(),
                                defaults.clone().declared_as_member(cls_name),
                            );
                        }
                    }
                    if let Entry::Property(prop) = entry
                        && !has_modifier(&prop.modifiers, Modifier::Local)
                        && &*prop.name != "output"
                    {
                        push_base_property(late_inherited_properties, prop);
                        if let Ok(Some(value)) = self.eval_property(prop, scope, depth) {
                            scope.set(&prop.name, value);
                        }
                    }
                }
                *super_members = Some(self.module_super_members(Path::new(uri), base_obj, true));
                *super_name = Some(module_display_name(&ext_module, Path::new(uri)));
            }
        }
        Ok(())
    }

    /// Bind the imports `module` reads in `scope`. Returns the imports of a
    /// module this one amends or extends, by alias and path: those bind once
    /// that base is evaluated.
    #[allow(clippy::too_many_arguments)]
    fn bind_imports(
        &mut self,
        module: &Module,
        path: &Path,
        depth: usize,
        evaluated_as_base: bool,
        scope: &mut Scope,
        referenced_imports: &HashSet<Name>,
        import_field_uses: &HashMap<String, ImportUse>,
        inherited_local_paths: &[PathBuf],
    ) -> Result<Vec<(String, PathBuf)>> {
        let mut deferred_inherited_imports = Vec::new();

        // Process imports
        for import in &module.imports {
            // A relative import inside a remote module resolves against that URL.
            let resolved_uri = self.resolve_relative(path, &import.uri);
            let uri: &str = resolved_uri.as_deref().unwrap_or(&import.uri);

            // Handle glob imports: import* "dir/*.pkl" as Alias
            if import.is_glob {
                let alias = import
                    .alias
                    .clone()
                    .ok_or_else(|| Error::Eval("import* requires an alias".into()))?;
                if !referenced_imports.contains(alias.as_str()) {
                    continue;
                }

                // Code in other modules can read the alias without being analyzed
                // here: an amended or extended base reads it from this module's
                // scope, and a module amending or extending this one inherits it.
                let requested =
                    if module.amends.is_none() && module.extends.is_none() && !evaluated_as_base {
                        glob_index_keys(import_field_uses, &alias)
                    } else {
                        None
                    };
                let mapping = self.eval_glob_import(uri, path, depth, requested.as_ref())?;
                scope.declare(alias, mapping);
                continue;
            }

            if uri.starts_with("https://") || uri.starts_with("http://") {
                // HTTP import
                let alias = import
                    .alias
                    .clone()
                    .or_else(|| remote_import_alias(uri))
                    .unwrap_or_default();
                if !referenced_imports.contains(alias.as_str()) {
                    continue;
                }
                let requested = requested_fields_for_import(import_field_uses, &alias);
                let source = self.fetch_source(uri)?;
                let imported_val = {
                    let tokens = lexer::lex_named(&source, uri)?;
                    let imp_module = self.parse_registered(&tokens, &source, uri)?;
                    self.eval_module_with_scope(
                        &imp_module,
                        Path::new(uri),
                        depth + 1,
                        None,
                        requested,
                    )?
                };
                self.bind_import_type_aliases(
                    scope,
                    &alias,
                    Path::new(uri),
                    &imported_val,
                    alias_use(module, evaluated_as_base, import_field_uses, &alias),
                );
                scope.declare(&alias, imported_val);
                scope.set_module_identity(alias, canonical_remote_module_identity(uri));
                continue;
            }

            if uri.starts_with("package://") {
                self.check_module_allowed(uri)?;
                let pkg = self.resolve_package(uri)?;
                self.note_package_base(uri, &pkg);
                let alias = import
                    .alias
                    .clone()
                    .or_else(|| remote_import_alias(uri))
                    .unwrap_or_default();
                if !referenced_imports.contains(alias.as_str()) {
                    continue;
                }
                let requested = requested_fields_for_import(import_field_uses, &alias);
                // For zip packages, extract to temp dir and eval as local file
                if let PackageSource::Zip(zip_url, _) = &pkg {
                    #[cfg(feature = "package-zip")]
                    {
                        let pkg_dir = self.extract_package_zip(zip_url)?;
                        let fragment = uri.split_once('#').map(|(_, f)| f).unwrap_or("");
                        let file_path = fragment.strip_prefix('/').unwrap_or(fragment);
                        let local_path = pkg_dir.join(file_path);
                        let imported_val = self.eval_file_with_requested_fields(
                            &local_path,
                            depth + 1,
                            requested,
                        )?;
                        let identity = self.module_type_namespace(&local_path);
                        self.bind_import_type_aliases(
                            scope,
                            &alias,
                            &local_path,
                            &imported_val,
                            alias_use(module, evaluated_as_base, import_field_uses, &alias),
                        );
                        scope.declare(&alias, imported_val);
                        scope.set_module_identity(alias, identity);
                        continue;
                    }
                    #[cfg(not(feature = "package-zip"))]
                    {
                        return Err(Error::Unsupported(format!(
                            "package zip imports require pklr's 'package-zip' feature: {zip_url}"
                        )));
                    }
                }
                let url = match &pkg {
                    PackageSource::Direct { url, .. } => url.clone(),
                    PackageSource::Zip(..) => unreachable!(),
                };
                let root = match &pkg {
                    PackageSource::Direct { root, .. } => root,
                    PackageSource::Zip(..) => unreachable!(),
                };
                let source = self.fetch_direct_package_source(&url, root)?;
                let imported_val = {
                    let tokens = lexer::lex_named(&source, &url)?;
                    let imp_module = self.parse_registered(&tokens, &source, &url)?;
                    self.eval_module_with_scope(
                        &imp_module,
                        Path::new(&url),
                        depth + 1,
                        None,
                        requested,
                    )?
                };
                self.bind_import_type_aliases(
                    scope,
                    &alias,
                    Path::new(&url),
                    &imported_val,
                    alias_use(module, evaluated_as_base, import_field_uses, &alias),
                );
                scope.declare(&alias, imported_val);
                scope.set_module_identity(alias, url);
                continue;
            }

            // Handle pkl: standard library imports
            if let Some(module_name) = uri.strip_prefix("pkl:") {
                let stdlib_val = self.stdlib_module(module_name, depth)?;
                let alias = import
                    .alias
                    .clone()
                    .unwrap_or_else(|| module_name.to_string());
                if !referenced_imports.contains(alias.as_str()) {
                    continue;
                }
                scope.declare(alias.clone(), stdlib_val);
                // The binding records which standard library module it is, so
                // a type qualified through it (`base.Regex`) can be told from a
                // member of another value.
                scope.set_module_identity(alias, format!("pkl:{module_name}"));
                continue;
            }

            // Skip other non-local imports
            if uri.contains("://") && !uri.starts_with("file://") {
                continue;
            }

            // A `modulepath:` or reader import that is used is checked by its
            // URI before the module path or the reader is asked for it; one
            // that is not used is never looked up. A malformed URI is reported
            // either way.
            let path_alias = if self.is_path_scheme(uri) {
                let alias = path_scheme_import_alias(import.alias.as_deref(), uri)?;
                if !referenced_imports.contains(alias.as_str()) {
                    continue;
                }
                self.check_module_path_uri(uri)?;
                Some(alias)
            } else {
                None
            };
            let import_path = self.local_file_path(path, uri)?;
            let alias = path_alias
                .or_else(|| import.alias.clone())
                .unwrap_or_else(|| default_import_alias(&import_path));
            if !referenced_imports.contains(alias.as_str()) {
                // Unused imports are intentionally lazy: missing local paths are
                // reported only if the imported binding is actually referenced.
                continue;
            }
            self.check_import_allowed(uri, &import_path)?;
            if !self.path_exists_io(&import_path)? {
                return Err(Error::ImportNotFound(import_path.display().to_string()));
            }
            let mut inherited_path = None;
            for candidate in inherited_local_paths {
                if self.same_local_path(candidate, &import_path)? {
                    inherited_path = Some(candidate);
                    break;
                }
            }
            if let Some(inherited_path) = inherited_path {
                deferred_inherited_imports.push((alias, inherited_path.clone()));
                continue;
            }
            {
                let requested = requested_fields_for_import(import_field_uses, &alias);
                let imported_val =
                    self.eval_file_with_requested_fields(&import_path, depth + 1, requested)?;
                let identity = self.module_type_namespace(&import_path);
                self.bind_import_type_aliases(
                    scope,
                    &alias,
                    &import_path,
                    &imported_val,
                    alias_use(module, evaluated_as_base, import_field_uses, &alias),
                );
                scope.declare(&alias, imported_val);
                scope.set_module_identity(alias, identity);
            }
        }
        Ok(deferred_inherited_imports)
    }
}

/// The name a local import binds when it has no `as` alias: the stem of the
/// file it resolves to.
/// Whether the constraints of `ty` read, directly or through the members of
/// `members` they call or name (a method, a `local`, another property), a
/// member the module `redeclared`. A read through the module itself (`module`,
/// `this`, a computed key) can reach any of them.
fn constraint_reads_redeclared(
    ty: &crate::parser::TypeExpr,
    members: &HashMap<&str, &Property>,
    redeclared: &HashSet<&str>,
) -> bool {
    let mut pending: Vec<Name> = Vec::new();
    let mut seen: HashSet<Name> = HashSet::default();
    let mut reads = type_reference_names(ty);
    type_module_member_reads(ty, &mut reads);
    pending.extend(reads);
    while let Some(name) = pending.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        if redeclared.contains(&*name) {
            return true;
        }
        if matches!(&*name, "module" | "this" | "outer") || &*name == DYNAMIC_SIBLING_REF {
            if redeclared.is_empty() {
                continue;
            }
            return true;
        }
        if let Some(member) = members.get(&*name) {
            pending.extend(property_reference_names(member));
            let mut reads = HashSet::default();
            if let Some(ty) = &member.type_ann {
                type_module_member_reads(ty, &mut reads);
            }
            pending.extend(reads);
        }
    }
    false
}

fn default_import_alias(import_path: &Path) -> String {
    import_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

/// The name an import of the `modulepath:` or reader URI `uri` binds: its
/// `as` alias, or else the stem of the URI's decoded, normalized last path
/// segment, which is the file a resolved import is named by. A malformed URI
/// is an error whether or not the import has an alias; one that climbs out of
/// its root is named by its decoded last segment, and found to name nothing
/// only if it is used.
fn path_scheme_import_alias(alias: Option<&str>, uri: &str) -> Result<String> {
    let last = match super::loading::module_path_segments(uri) {
        Ok(mut segments) => segments.pop(),
        Err(Error::ImportNotFound(_)) => None,
        Err(error) => return Err(error),
    };
    if let Some(alias) = alias {
        return Ok(alias.to_string());
    }
    let last = last.unwrap_or_else(|| {
        let path = uri.split(['?', '#']).next().unwrap_or_default();
        let decoded = super::resource::percent_decode(path);
        decoded
            .rsplit('/')
            .find(|part| !part.is_empty())
            .unwrap_or_default()
            .to_string()
    });
    Ok(default_import_alias(Path::new(&last)))
}

/// The name an import without an `as` alias binds, for the URIs that are not
/// local files: an http(s) or package module is named by the last segment of
/// its path (of the fragment, for a package), a `pkl:` module by its name.
fn remote_import_alias(uri: &str) -> Option<String> {
    let last_segment = |path: &str| {
        let name = path.rsplit('/').next().unwrap_or(path);
        name.strip_suffix(".pkl").unwrap_or(path).to_string()
    };
    if uri.starts_with("https://") || uri.starts_with("http://") {
        Some(last_segment(uri))
    } else if uri.starts_with("package://") {
        let fragment = uri.split_once('#').map(|(_, f)| f).unwrap_or("");
        Some(last_segment(fragment.strip_prefix('/').unwrap_or(fragment)))
    } else {
        uri.strip_prefix("pkl:").map(str::to_string)
    }
}

/// Standard library types that are not annotation classes.
pub(super) const STDLIB_NON_ANNOTATION_TYPES: &[&str] = &[
    "Any",
    "Null",
    "Boolean",
    "Number",
    "Int",
    "Float",
    "String",
    "Duration",
    "DataSize",
    "Regex",
    "Object",
    "Dynamic",
    "Typed",
    "Listing",
    "Mapping",
    "List",
    "Set",
    "Map",
    "Pair",
    "IntSeq",
    "Function",
    "Function0",
    "Function1",
    "Function2",
    "Function3",
    "Function4",
    "Function5",
    "VarArgs",
    "Bytes",
    "Collection",
    "Module",
    "Class",
    "TypeAlias",
];

/// Check that each annotation on a module property names an annotation
/// class: a subclass of `Annotation`, not another class or a value.
/// The fields of the import `alias` that `module` reads, when that is all that
/// reads it. A module that amends, extends or is a base is read by code this
/// analysis does not see, so it gets every alias.
fn alias_use<'a>(
    module: &Module,
    evaluated_as_base: bool,
    uses: &'a HashMap<String, ImportUse>,
    alias: &str,
) -> Option<&'a HashSet<Name>> {
    if module.amends.is_some() || module.extends.is_some() || evaluated_as_base {
        return None;
    }
    match uses.get(alias) {
        Some(ImportUse::Fields(fields)) => Some(fields),
        _ => None,
    }
}

/// A member `name` of a module's scope, which may be dotted (`dep.Item`: a
/// member of an import).
#[inline(never)]
fn dotted_snapshot_value<'a>(values: &'a ScopeMap, name: &str) -> Option<&'a Value> {
    let (root, rest) = name.split_once('.')?;
    let mut value = values.get(root)?;
    for part in rest.split('.') {
        let Value::Object(members, _) = value else {
            return None;
        };
        value = members.get(part)?;
    }
    Some(value)
}

pub(super) fn check_module_annotations(module: &Module, scope: &Scope) -> Result<()> {
    let annotated = module
        .body
        .iter()
        .any(|entry| matches!(entry, Entry::Property(prop) if !prop.annotations.is_empty()));
    if !annotated {
        return Ok(());
    }
    let classes: HashMap<&str, Option<&str>> = module
        .body
        .iter()
        .filter_map(|entry| match entry {
            Entry::ClassDef(name, _, parent, _) => Some((name.as_str(), parent.as_deref())),
            _ => None,
        })
        .collect();
    let properties: HashSet<&str> = module
        .body
        .iter()
        .filter_map(|entry| match entry {
            Entry::Property(prop) => Some(prop.name.as_ref()),
            _ => None,
        })
        .collect();
    let resolve_alias = |name: &str| -> Option<String> {
        let mut current = name.to_string();
        let mut seen = HashSet::default();
        while let Some(ty) = scope.get_type_alias(&current) {
            match ty {
                crate::parser::TypeExpr::Named(target)
                    if !target.starts_with('*') && seen.insert(current.clone()) =>
                {
                    current = target.clone();
                }
                _ => return None,
            }
        }
        Some(current)
    };
    let is_annotation_class = |name: &str| {
        let mut current = name.to_string();
        for _ in 0..=classes.len() {
            match classes.get(current.as_str()) {
                Some(Some(parent)) => match resolve_alias(parent) {
                    Some(parent) => current = parent,
                    None => return false,
                },
                Some(None) => return false,
                None => return !STDLIB_NON_ANNOTATION_TYPES.contains(&current.as_str()),
            }
        }
        false
    };
    for entry in module.body.iter() {
        let Entry::Property(prop) = entry else {
            continue;
        };
        for annotation in &prop.annotations {
            if annotation.name.contains('.') {
                continue;
            }
            let Some(resolved) = resolve_alias(&annotation.name) else {
                return Err(Error::Eval("Expected an annotation class.".into()));
            };
            let name = resolved.as_str();
            if classes.contains_key(name) {
                if !is_annotation_class(name) {
                    return Err(Error::Eval("Expected an annotation class.".into()));
                }
                continue;
            }
            if scope.get_type_alias(name).is_some() {
                continue;
            }
            if name == annotation.name && properties.contains(name) {
                return Err(Error::Eval(format!(
                    "Expected `{name}` to be a type, but it is not."
                )));
            }
            match scope.get(name) {
                Some(Value::String(marker)) if &**marker == name => {
                    if name != "Annotation" && STDLIB_NON_ANNOTATION_TYPES.contains(&name) {
                        return Err(Error::Eval("Expected an annotation class.".into()));
                    }
                }
                Some(Value::Object(_, Some(source)))
                    if source.type_name.as_deref() == Some(name) => {}
                Some(_) => {
                    return Err(Error::Eval(format!(
                        "Expected `{name}` to be a type, but it is not."
                    )));
                }
                None if STDLIB_NON_ANNOTATION_TYPES.contains(&name) => {
                    return Err(Error::Eval("Expected an annotation class.".into()));
                }
                None => {}
            }
        }
    }
    Ok(())
}

/// Make standard-library module members available through both the module
/// object and bare names in a module that amends or extends it.
pub(super) fn inherit_stdlib_module(name: &str, base_obj: &mut ObjectMap, scope: &mut Scope) {
    if let Value::Object(members, _) = stdlib_module(name) {
        for (member, value) in members.iter() {
            base_obj.insert(member.clone(), value.clone());
            scope.set(member, value.clone());
        }
    }
}

/// Whether re-evaluating a late-bound property reproduced `old`.
///
/// Cheap and conservative: a lambda or an object that carries its definition
/// scope only counts as unchanged when it is the very same allocation, since
/// comparing the scopes they capture is as costly as the evaluation itself.
/// A false "changed" only costs another pass.
pub(super) fn settled_eq(old: Option<&Value>, new: Option<&Value>) -> bool {
    match (old, new) {
        (None, None) => true,
        (Some(old), Some(new)) => match (old, new) {
            (Value::Object(left, left_source), Value::Object(right, right_source)) => {
                let same_source = match (left_source, right_source) {
                    (None, None) => true,
                    (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                    _ => false,
                };
                same_source
                    && (Arc::ptr_eq(left, right)
                        || (left.len() == right.len()
                            && left.iter().zip(right.iter()).all(
                                |((left_key, left_value), (right_key, right_value))| {
                                    left_key == right_key
                                        && settled_eq(Some(left_value), Some(right_value))
                                },
                            )))
            }
            (Value::List(left), Value::List(right)) => {
                left.kind() == right.kind()
                    && left.len() == right.len()
                    && left
                        .iter()
                        .zip(right.iter())
                        .all(|(left, right)| settled_eq(Some(left), Some(right)))
            }
            (Value::Float(left), Value::Float(right)) => left.to_bits() == right.to_bits(),
            (Value::Lambda(..), _) | (_, Value::Lambda(..)) => false,
            _ => old == new,
        },
        _ => false,
    }
}

/// The source that names a module's class, so `module.getClass()` can tell
/// which module the value is.
/// The scope variable that holds the source a module's own value carries, so
/// the value knows which of its members the module declares `hidden`.
const MODULE_HIDDEN: &str = "\0module-hidden";

/// The prefix of the scope variable that holds the value a base made of a
/// member this module amends, which the amendment builds on.
/// The name a member kept as evaluated is bound to (see `settled_member`).
const SETTLED: &str = "\0settled-member";

const BASE_VALUE: &str = "\0base-value:";

/// The value of a module as seen from inside it: `module` and `this`.
/// It captures the module's scope as it is, where an amendment of the value
/// evaluates the module's declarations.
fn module_snapshot(scope: &Scope, props: &Arc<ObjectMap>) -> Value {
    let Some(Value::Object(_, Some(source))) = scope.get(MODULE_HIDDEN) else {
        unreachable!("a module's scope holds its source before it is read")
    };
    let mut source = (**source).clone();
    source.captured = SourceScope::lazy(scope, Vec::new(), Vec::new());
    Value::Object(Arc::clone(props), Some(Arc::new(source)))
}

fn module_binding_source(name: &str, namespace: &str) -> Arc<ObjectSource> {
    module_source(name, Some(stdlib::module_class_identity(name, namespace)))
}

/// The source of a value of module `name`.
fn module_source(name: &str, type_identity: Option<String>) -> Arc<ObjectSource> {
    Arc::new(ObjectSource {
        entries: Vec::new().into(),
        captured: SourceScope::default(),
        hidden_members: Default::default(),
        body_members: HashSet::default(),
        is_open: true,
        is_abstract: false,
        type_name: None,
        type_identity,
        parent_type_names: Vec::new(),
        parent_type_identities: Vec::new(),
        entry_scopes: Vec::new(),
        evaluated_properties: Vec::new(),
        elements: Vec::new(),
        mapping_value_types: Vec::new(),
        deprecated: IndexMap::new(),
        declared_as: None,
        poisoned_members: None,
        module_annotations: None,
        kind: ObjectKind::Object,
        is_parsed_json: false,
        // A source with no entries declares nothing of its own.
        module: Some(ModuleIdentity {
            name: name.into(),
            declares_all: false,
        }),
        module_path: None,
        prototype: None,
    })
}

#[cfg(test)]
thread_local! {
    /// How many times the late-binding passes called `same_data`, on this thread.
    static SAME_DATA_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn same_data_counted(old: &Value, new: &Value) -> bool {
    #[cfg(test)]
    SAME_DATA_CHECKS.with(|checks| checks.set(checks.get() + 1));
    old.same_data(new)
}

/// How the values a late-binding pass produced compare with the ones they
/// replace, the largest over all of them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Change {
    /// Each value is one `settled_eq` accepts.
    None,
    /// Each value is the same data, but one holds an object or lambda made
    /// anew, which captured the scope as it now stands.
    Capture,
    /// A value is different data.
    Data,
}

impl Change {
    /// The larger of `self` and how `new` compares with `old`. Only a value
    /// that holds an object, list or lambda can be the same data without being
    /// one `settled_eq` accepts, so a scalar that differs is different data
    /// at once. `same_data` is only called if `can_stop` says a quiet pass
    /// could end the loop.
    fn then(self, old: Option<&Value>, new: &Value, can_stop: impl Fn() -> bool) -> Self {
        if self == Self::Data {
            return self;
        }
        let this = if settled_eq(old, Some(new)) {
            Self::None
        } else if matches!(new, Value::Object(..) | Value::List(_) | Value::Lambda(..))
            && old.is_some_and(|old| can_stop() && same_data_counted(old, new))
        {
            Self::Capture
        } else {
            Self::Data
        };
        self.max(this)
    }
}

pub(super) fn stdlib_module(name: &str) -> Value {
    if let Some(module) = stdlib::module(name) {
        return module;
    }
    let mut map = ObjectMap::default();
    if name == "base" {
        map.insert("Regex".into(), Value::String("Regex".into()));
    }
    if name == "test" {
        for (method, builtin) in [("catch", TEST_CATCH), ("catchOrNull", TEST_CATCH_OR_NULL)] {
            map.insert(method.into(), builtin_function(builtin, &["fun"]));
        }
    }
    Value::Object(Arc::new(map), None)
}

/// Late-binding passes re-evaluate every inherited property. They must stop
/// once the values settle, not run once per inherited property.
#[cfg(all(test, feature = "native-io"))]
mod late_binding_pass_tests {
    use super::{Entry, Evaluator, Property, forward_reference_chain};

    /// How many properties the template declares.
    const PROPERTIES: usize = 60;

    /// A pass per property over `PROPERTIES` properties takes more than
    /// `PROPERTIES` passes; settling takes a few.
    const MAX_PASSES: usize = PROPERTIES / 4;

    /// A directory of modules, removed when dropped.
    struct Modules(std::path::PathBuf);

    impl Drop for Modules {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Evaluate `Child.pkl` from the modules in `files`, and return the result
    /// with the number of late-binding passes it ran.
    fn try_evaluate_modules(
        files: &[(&str, &str)],
    ) -> (Result<serde_json::Value, crate::Error>, usize) {
        let dir = Modules(std::env::temp_dir().join(format!(
            "pklr-late-passes-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )));
        std::fs::create_dir_all(&dir.0).unwrap();
        for (name, source) in files {
            std::fs::write(dir.0.join(name), source).unwrap();
        }
        let mut evaluator = Evaluator::default();
        let value = evaluator.eval_file(&dir.0.join("Child.pkl"));
        (
            value.map(|value| value.to_json()),
            evaluator.late_passes_run,
        )
    }

    /// [`try_evaluate_modules`] for modules that evaluate.
    fn evaluate_modules(files: &[(&str, &str)]) -> (serde_json::Value, usize) {
        let (value, passes) = try_evaluate_modules(files);
        (value.unwrap(), passes)
    }

    /// A chain of modules, each amending the one before and adding a member to
    /// `x`, evaluates what the first module put in `x` a number of times that
    /// grows with the length of the chain, not with its square: the last module
    /// rebuilds `x` from every layer once, and each module before it evaluates
    /// its own amendment once.
    #[test]
    fn amending_a_member_down_a_chain_evaluates_it_linearly() {
        for depth in [4usize, 8, 12, 16] {
            let dir = Modules(
                std::env::temp_dir()
                    .join(format!("pklr-chain-evals-{}-{depth}", std::process::id())),
            );
            std::fs::create_dir_all(&dir.0).unwrap();
            std::fs::write(dir.0.join("m0.pkl"), "x { a = trace(1) }\n").unwrap();
            for n in 1..=depth {
                std::fs::write(
                    dir.0.join(format!("m{n}.pkl")),
                    format!("amends \"m{}.pkl\"\nx {{ k{n} = {n} }}\n", n - 1),
                )
                .unwrap();
            }
            let mut evaluator = Evaluator::default();
            let json = evaluator
                .eval_file(&dir.0.join(format!("m{depth}.pkl")))
                .unwrap()
                .to_json();

            assert_eq!(json["x"][format!("k{depth}")], depth);
            assert!(
                evaluator.traces_run <= 2 * depth + 4,
                "{} evaluations of `trace(1)` through {depth} amending modules (at most {} expected)",
                evaluator.traces_run,
                2 * depth + 4
            );
        }
    }

    /// A body amending a member of the module it amends builds on the value
    /// the base made: the base's expression is evaluated once, as in Pkl.
    #[test]
    fn amending_a_base_member_evaluates_its_expression_once() {
        let dir = Modules(std::env::temp_dir().join(format!(
            "pklr-amended-evals-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )));
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(dir.0.join("base.pkl"), "x = trace(new Dynamic { a = 1 })\n").unwrap();
        std::fs::write(dir.0.join("main.pkl"), "amends \"base.pkl\"\nx { b = 2 }\n").unwrap();
        let mut evaluator = Evaluator::default();
        let json = evaluator
            .eval_file(&dir.0.join("main.pkl"))
            .unwrap()
            .to_json();

        assert_eq!(json["x"], serde_json::json!({"a": 1, "b": 2}));
        assert_eq!(evaluator.traces_run, 1);
    }

    /// Evaluate `main.pkl` beside `lib.pkl` and return the JSON with the
    /// number of `trace` calls the evaluation ran.
    fn traces_of(lib: &str, main: &str) -> (serde_json::Value, usize) {
        let dir = Modules(std::env::temp_dir().join(format!(
            "pklr-partial-traces-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )));
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(dir.0.join("lib.pkl"), lib).unwrap();
        std::fs::write(dir.0.join("main.pkl"), main).unwrap();
        let mut evaluator = Evaluator::default();
        let json = evaluator
            .eval_file(&dir.0.join("main.pkl"))
            .unwrap()
            .to_json();
        (json, evaluator.traces_run)
    }

    /// A module that one import read for some members and that is then
    /// amended whole evaluates each member once, as Pkl does: making the
    /// module whole does not run what the narrowed import already ran.
    #[test]
    fn a_narrowed_module_made_whole_runs_a_member_once() {
        let (json, traces) = traces_of(
            "port: Int(this > 0) = 80\nt = trace(1)\nfunction get() = module\n",
            "import \"lib.pkl\"\na = lib.t\nb = (lib.get()) { port = 81; t = 99 }\n",
        );
        assert_eq!(json["b"], serde_json::json!({"port": 81, "t": 99}));
        assert_eq!(traces, 1);
    }

    /// Evaluate `Child.pkl`, which amends `Template.pkl`.
    fn evaluate_amendment(template: &str, child: &str) -> (serde_json::Value, usize) {
        evaluate_modules(&[("Template.pkl", template), ("Child.pkl", child)])
    }

    #[test]
    fn amending_module_does_not_run_a_pass_per_inherited_property() {
        // `base`, then `p1 = base + 1`, `p2 = p1 + 1`, and so on.
        let mut template = String::from("base = 1\n");
        for n in 1..=PROPERTIES {
            let previous = if n == 1 {
                "base".to_string()
            } else {
                format!("p{}", n - 1)
            };
            template.push_str(&format!("p{n} = {previous} + 1\n"));
        }
        let (json, passes) = evaluate_amendment(&template, "amends \"Template.pkl\"\nbase = 10\n");

        assert_eq!(json[format!("p{PROPERTIES}")], 10 + PROPERTIES);
        assert!(
            passes <= MAX_PASSES,
            "{passes} late-binding passes for {PROPERTIES} properties (at most {MAX_PASSES} expected)"
        );
    }

    /// A template of objects and a lambda, which keep the scope they were made
    /// in and so are never the same allocation twice, settles in a few passes
    /// as one of plain values does.
    #[test]
    fn amending_a_template_of_objects_does_not_run_a_pass_per_property() {
        let mut template = String::from("base = 1\nadd = (x) -> x + base\n");
        for n in 1..=PROPERTIES {
            template.push_str(&format!(
                "o{n} = new {{ v = base; w = add.apply({n}); items = new Listing {{ base }} }}\n"
            ));
        }
        let (json, passes) = evaluate_amendment(&template, "amends \"Template.pkl\"\nbase = 10\n");

        assert_eq!(json[format!("o{PROPERTIES}")]["v"], 10);
        assert_eq!(json[format!("o{PROPERTIES}")]["w"], 10 + PROPERTIES);
        assert_eq!(json["o1"]["items"][0], 10);
        assert!(
            passes <= MAX_PASSES,
            "{passes} late-binding passes for {PROPERTIES} objects (at most {MAX_PASSES} expected)"
        );
    }

    /// The same, where a module between them amends each object, so that the
    /// amendments are late-bound too, and the last module overrides what the
    /// objects read.
    #[test]
    fn amending_amended_objects_does_not_run_a_pass_per_property() {
        let mut template = String::from("base = 1\n");
        let mut middle = String::from("amends \"Template.pkl\"\n");
        for n in 1..=PROPERTIES {
            template.push_str(&format!("o{n} = new {{ a = {n}; b = base }}\n"));
            middle.push_str(&format!("o{n} {{ a = {} }}\n", n + 1));
        }
        let (json, passes) = evaluate_modules(&[
            ("Template.pkl", &template),
            ("Middle.pkl", &middle),
            ("Child.pkl", "amends \"Middle.pkl\"\nbase = 10\n"),
        ]);

        assert_eq!(json[format!("o{PROPERTIES}")]["a"], PROPERTIES + 1);
        assert_eq!(json[format!("o{PROPERTIES}")]["b"], 10);
        assert_eq!(json["o1"]["b"], 10);
        assert!(
            passes <= 2 * MAX_PASSES,
            "{passes} late-binding passes for {PROPERTIES} amended objects"
        );
    }

    /// `x0 = x1`, `x1 = x2`, and so on to `x{reads} = 1`, with an unrelated
    /// `w` for the amending module to override, so no value ever changes.
    fn chain_of_reads(reads: usize) -> String {
        let mut template = String::new();
        for n in 0..reads {
            template.push_str(&format!("x{n} = x{}\n", n + 1));
        }
        template.push_str(&format!("x{reads} = 1\nw = 0\n"));
        template
    }

    /// The same chain, of objects: each is made anew by every pass, capturing
    /// the scope as it then stands.
    fn chain_of_objects(reads: usize) -> String {
        let mut template = String::new();
        for n in 0..reads {
            template.push_str(&format!("x{n} = new {{ v = x{}.v }}\n", n + 1));
        }
        template.push_str(&format!("x{reads} = new {{ v = 1 }}\nw = 0\n"));
        template
    }

    /// A chain of lambdas that each read the whole module, `f1` to `f{n}`.
    fn chain_of_lambdas_reading_the_module(n: usize) -> String {
        let mut template = String::from("res = f1.apply(1)\n");
        for k in 1..n {
            template.push_str(&format!(
                "hidden f{k} = (x) -> module.f{}.apply(x)\n",
                k + 1
            ));
        }
        template.push_str(&format!("hidden f{n} = (x) -> x + 1\n"));
        template
    }

    /// Where the chain of forward references plus the margin is as long as
    /// the passes can run, no run of quiet passes can end them, so only
    /// `settled_eq` can. The lambdas here capture the module and are never
    /// reproduced, so every pass runs, as on a build without the quiet-pass
    /// rule, and `same_data` is not called, which would walk everything
    /// each captured scope holds on every pass.
    #[test]
    fn a_chain_no_quiet_pass_can_end_never_compares_by_data() {
        // The 30 nested lambda calls need more than a default test thread's
        // stack in a debug build, so run on a roomier one.
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(|| {
                let child = "amends \"Template.pkl\"\n";
                let (json, passes) =
                    evaluate_amendment(&chain_of_lambdas_reading_the_module(26), child);
                assert_eq!(json["res"], 2);
                // The template's own pass and pass 0 of the amending module, then
                // a pass for each of the inherited properties, and one more.
                assert_eq!(passes, 2 + 27, "every pass runs");
                assert_eq!(super::SAME_DATA_CHECKS.with(std::cell::Cell::get), 0);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// The chain and the margin as long as the passes, to the pass: the last
    /// quiet pass would be the last pass, so nothing is compared either. Six
    /// properties, a chain of four reads and two passes of margin.
    #[test]
    fn a_chain_exactly_as_long_as_the_passes_is_never_compared_by_data() {
        let child = "amends \"Template.pkl\"\nw = 5\n";
        let (_, passes) = evaluate_amendment(&chain_of_objects(4), child);
        assert_eq!(passes, 1 + 1 + 6, "every pass runs");
        assert_eq!(super::SAME_DATA_CHECKS.with(std::cell::Cell::get), 0);
    }

    /// The guard above must not turn the comparison off where it can end the
    /// passes: a chain of four reads and the margin are fewer passes than
    /// the template has properties.
    #[test]
    fn a_chain_a_quiet_pass_can_end_is_compared_by_data() {
        let child = "amends \"Template.pkl\"\nw = 5\n";
        let mut template = chain_of_objects(4);
        for n in 0..8 {
            template.push_str(&format!("y{n} = {n}\n"));
        }
        let (_, passes) = evaluate_amendment(&template, child);
        assert!(passes < 2 * 6, "{passes} passes");
        assert!(super::SAME_DATA_CHECKS.with(std::cell::Cell::get) > 0);
    }

    /// The same chain, of objects that differ from one pass to the next only
    /// in their bare elements, which are not in the member map: each holds
    /// the elements of the next, and the last holds `base`.
    fn chain_of_elements(reads: usize) -> String {
        let mut template = String::from("base = 1\n");
        for n in 0..reads {
            template.push_str(&format!(
                "x{n} = new Dynamic {{ w{n} = 0; ...x{} }}\n",
                n + 1
            ));
        }
        template.push_str(&format!(
            "x{reads} = new Dynamic {{ w{reads} = 0; base }}\n"
        ));
        template
    }

    /// A change that shows only in the elements of an object is a change, and
    /// keeps the passes running as one in a member does.
    #[test]
    fn a_change_only_in_elements_restarts_the_quiet_count() {
        let child = "amends \"Template.pkl\"\nbase = 10\n";
        let (_, short) = evaluate_amendment(&chain_of_elements(3), child);
        let (_, long) = evaluate_amendment(&chain_of_elements(9), child);
        // The template's own pass and pass 0, then the passes the last change
        // takes to arrive (one per link, as the elements travel the chain)
        // and the quiet ones that follow it: the chain and the margin.
        assert_eq!((short, long), (7, 13));
    }

    /// Values that every pass reproduces end the passes at the first that
    /// changes nothing, however long the chain: that pass would be repeated.
    /// Counted: the template's own pass and pass 0 of the amending module.
    #[test]
    fn reproduced_values_end_the_passes_at_the_first_that_changes_nothing() {
        let child = "amends \"Template.pkl\"\nw = 5\n";
        let (_, short) = evaluate_amendment(&chain_of_reads(0), child);
        let (_, long) = evaluate_amendment(&chain_of_reads(40), child);
        assert_eq!((short, long), (2, 2));
    }

    /// Readers of the whole module read every property, and two of them read
    /// each other. That must not keep the passes of a template of plain values
    /// running: nothing in it captures a scope.
    #[test]
    fn readers_of_the_module_do_not_keep_plain_values_from_settling() {
        let mut template = String::from("base = 1\n");
        for n in 0..PROPERTIES {
            template.push_str(&format!("p{n} = base + {n}\n"));
        }
        template.push_str("hidden m0 = module.base\nhidden m1 = this.base\n");
        let (json, passes) = evaluate_amendment(&template, "amends \"Template.pkl\"\nbase = 10\n");
        assert_eq!(json["p0"], 10);
        assert!(passes <= 3, "{passes} late-binding passes");
    }

    /// Passes that change nothing the data shows still run until more of them
    /// than the longest chain of forward references have passed, and that is
    /// what carries a change through a capture that lags behind. Counted: the
    /// template's own pass, pass 0 of the amending module, a pass for each
    /// of the four reads in the chain, and two quiet passes beyond it.
    #[test]
    fn quiet_passes_run_past_the_longest_forward_chain() {
        let child = "amends \"Template.pkl\"\nw = 5\n";
        // Properties enough that the passes are not capped by their number.
        let with_filler = |mut template: String| {
            for n in 0..12 {
                template.push_str(&format!("y{n} = {n}\n"));
            }
            template
        };
        let (_, without_reads) = evaluate_amendment(&with_filler(chain_of_objects(0)), child);
        let (_, with_reads) = evaluate_amendment(&with_filler(chain_of_objects(4)), child);
        assert_eq!((without_reads, with_reads), (1 + 1 + 2, 1 + 1 + 4 + 2));
    }

    /// A pass that fails and changes nothing is not repeated: errors are only
    /// reported on the last pass, so the passes go straight to it. Counted: the
    /// template's pass, pass 0 and the quiet passes of the amending module
    /// (two beyond a chain of none), and the last.
    #[test]
    fn a_settled_pass_that_still_fails_goes_straight_to_the_last() {
        let mut template = String::from("base = 1\nbad = base + throw(\"boom\")\n");
        for n in 0..PROPERTIES {
            template.push_str(&format!("o{n} = new {{ v = {n} }}\n"));
        }
        let (result, passes) = try_evaluate_modules(&[
            ("Template.pkl", &template),
            ("Child.pkl", "amends \"Template.pkl\"\nbase = 2\n"),
        ]);
        let message = result.unwrap_err().to_string();
        assert!(message.contains("boom"), "{message}");
        assert!(passes <= MAX_PASSES, "{passes} late-binding passes");
    }

    /// An override in the amending module ends a chain of reads: what it reads
    /// is not the template's property any more.
    #[test]
    fn an_overridden_property_ends_the_chain_of_reads() {
        let template = chain_of_objects(4);
        let (_, kept) = evaluate_amendment(&template, "amends \"Template.pkl\"\nw = 5\n");
        let (_, cut) = evaluate_amendment(
            &template,
            "amends \"Template.pkl\"\nw = 5\nx2 = new { v = 7 }\n",
        );
        assert!(
            cut < kept,
            "{cut} passes with the chain cut, {kept} without"
        );
    }

    /// A change can arrive after quiet passes. Each `o{n}` reads the next
    /// through an object it amends, which keeps the scope it was made in, so
    /// an override of `base` reaches `res` one capture per link without any
    /// value showing it on the way. Pass 3 changes `res` after passes 1 and 2
    /// found nothing different; the quiet passes are counted again from it,
    /// and six follow it: the chain of four forward references, and the
    /// margin of two. Dropping the reset ends the passes before `res` is right.
    #[test]
    fn a_change_after_quiet_passes_restarts_the_count() {
        let mut template = String::from("res = (o1) { go = true }.v\n");
        for n in 1..6 {
            template.push_str(&format!(
                "o{n} = new {{ go = false; v = if (go) (o{}) {{ go = true }}.v else 0 }}\n",
                n + 1
            ));
        }
        template
            .push_str("o6 = new { go = false; v = if (go) r else 0 }\nbase = 1\nr = base + 1\n");
        let (json, passes) = evaluate_amendment(&template, "amends \"Template.pkl\"\nbase = 10\n");
        assert_eq!(json["res"], 11);
        // The template's pass, and passes 0 to 9 of the amending module.
        assert_eq!(passes, 1 + 10);
    }

    /// The longest chain among the properties of `source`, listed `times`
    /// times in a row as an amending module lists those it inherits.
    fn longest_chain_listed(source: &str, times: usize) -> usize {
        let tokens = crate::lexer::lex(source).unwrap();
        let module = crate::parser::parse(&tokens).unwrap();
        let once: Vec<&Property> = module
            .body
            .iter()
            .filter_map(|entry| match entry {
                Entry::Property(prop) => Some(&**prop),
                _ => None,
            })
            .collect();
        let late: Vec<&Property> = (0..times).flat_map(|_| once.iter().copied()).collect();
        forward_reference_chain(&late)
    }

    fn longest_chain(source: &str) -> usize {
        longest_chain_listed(source, 1)
    }

    fn references(source: &str) -> Vec<String> {
        let tokens = crate::lexer::lex(source).unwrap();
        let module = crate::parser::parse(&tokens).unwrap();
        let Some(Entry::Property(prop)) = module.body.first() else {
            panic!("expected a property");
        };
        let mut names: Vec<String> = super::property_reference_names(prop)
            .iter()
            .map(|name| name.to_string())
            .collect();
        names.sort();
        names
    }

    /// A read by computed key names the module it indexes, so the chain does
    /// not need to treat `DYNAMIC_SIBLING_REF` itself as a read of everything.
    #[test]
    fn a_read_by_computed_key_names_the_module_it_reads_through() {
        for source in [
            "m = module[\"B\".toLowerCase()]\n",
            "m = this[\"B\".toLowerCase()]\n",
            "local m = module\n",
            "local m = this\n",
        ] {
            let names = references(source);
            assert!(
                names.iter().any(|name| name == "module" || name == "this"),
                "{source:?} references only {names:?}"
            );
        }
    }

    /// Which earlier copy of a property a later one reads changes how many
    /// forward references stand in its way: `b` reads the copy of `d` just
    /// before it, whose own read of `a` is not forward, and not the first.
    #[test]
    fn a_property_reads_the_latest_earlier_copy_of_what_it_reads() {
        let source = "d = a\nc = b + d\nb = d\na = 1\n";
        assert_eq!(longest_chain_listed(source, 2), 1);
    }

    #[test]
    fn properties_declared_after_what_they_read_have_no_forward_chain() {
        assert_eq!(longest_chain("a = 1\nb = a\nc = b + a\n"), 0);
    }

    #[test]
    fn each_read_of_a_later_property_adds_one_to_the_chain() {
        assert_eq!(longest_chain("c = b\nb = a\na = 1\n"), 2);
        assert_eq!(longest_chain("c = b\nb = 1\na = 1\n"), 1);
        assert_eq!(longest_chain("c = a\nb = a\na = 1\n"), 1);
    }

    #[test]
    fn a_property_that_reads_the_module_reads_every_other_property() {
        assert_eq!(longest_chain("m = module\nb = 1\n"), 1);
        assert_eq!(longest_chain("m = module\nb = a\na = 1\n"), 2);
        assert_eq!(longest_chain("b = 1\nm = module\n"), 0);
        assert_eq!(longest_chain("m = this\nb = 1\n"), 1);
    }

    #[test]
    fn a_property_that_reads_a_computed_key_reads_every_other_property() {
        assert_eq!(longest_chain("m = module[\"B\".toLowerCase()]\nb = 1\n"), 1);
    }

    #[test]
    fn properties_that_read_each_other_have_the_longest_possible_chain() {
        assert_eq!(longest_chain("a = b\nb = a\nc = 1\n"), 3);
    }

    #[test]
    fn a_property_that_reads_itself_has_the_longest_possible_chain() {
        assert_eq!(longest_chain("f = (x) -> f.apply(x)\nb = 1\n"), 2);
    }

    #[test]
    fn a_property_that_reads_through_outer_reads_every_other_property() {
        assert_eq!(longest_chain("o = new { v = outer.x }\nx = 1\n"), 1);
        assert_eq!(longest_chain("o = new { v = 1 }\nx = 1\n"), 0);
    }
}

/// Whether `prop` carries the `super` of the module that declared it.
fn binds_own_super(prop: &Property) -> bool {
    matches!(&prop.value, Some(Expr::TemplateLocals(bindings, _))
        if bindings.0.iter().any(|(name, _)| &**name == "super"))
}

/// The scope binding that names the module `super` stands for.
pub(super) const SUPER_MODULE_NAME: &str = "\0pklr:super-module";

/// Annotations `pkl:base` declares, which never convert a property.
pub(super) const STDLIB_ANNOTATIONS: &[&str] = &[
    "Deprecated",
    "Since",
    "AlsoKnownAs",
    "Unlisted",
    "DocExample",
    "SourceCode",
    "ModuleInfo",
];

/// Whether the annotation `name` is one of `pkl:base`'s annotation classes,
/// rather than a class the user declared under the same name. `bound` is what
/// the declaring scope binds `name` to.
pub(super) fn is_stdlib_annotation(name: &str, bound: Option<&Value>) -> bool {
    STDLIB_ANNOTATIONS.contains(&name)
        && !matches!(
            bound,
            Some(Value::Object(_, Some(source))) if source.kind == ObjectKind::Class
        )
}

/// `ty` without the `*` that marks a union's default arm, which names no
/// import of its own.
fn without_default_marks(ty: &crate::parser::TypeExpr) -> crate::parser::TypeExpr {
    use crate::parser::TypeExpr;
    let bare = |name: &str| name.strip_prefix('*').unwrap_or(name).to_string();
    match ty {
        TypeExpr::Named(name) => TypeExpr::Named(bare(name)),
        TypeExpr::Nullable(inner) => TypeExpr::Nullable(Box::new(without_default_marks(inner))),
        TypeExpr::Union(items) => {
            TypeExpr::Union(items.iter().map(without_default_marks).collect())
        }
        TypeExpr::Generic(name, arguments) => TypeExpr::Generic(
            bare(name),
            arguments.iter().map(without_default_marks).collect(),
        ),
        TypeExpr::Constrained(base, constraint, form) => {
            TypeExpr::Constrained(bare(base), constraint.clone(), *form)
        }
    }
}

/// The scope this module's own body `prop` is evaluated in again when it adds
/// elements: with the base module's member in place of what an earlier pass
/// made of it, which already holds them.
#[inline(never)]
fn base_amendment_scope(prop: &Property, scope: &Scope) -> Option<Scope> {
    let body = prop.body.as_ref()?;
    if !entries_add_elements(body) {
        return None;
    }
    let Some(Value::Object(members, _)) = scope.get("super") else {
        return None;
    };
    let base = members.get(prop.name.as_ref())?;
    let mut fresh = scope.clone();
    fresh.set(&prop.name, base.clone());
    Some(fresh)
}

/// The `local` properties, methods, classes and type aliases `module`
/// declares at its top level.
fn module_local_names(module: &Module) -> HashSet<Arc<str>> {
    module
        .body
        .iter()
        .filter_map(|entry| match entry {
            Entry::Property(prop) if has_modifier(&prop.modifiers, Modifier::Local) => {
                Some(Arc::from(&*prop.name))
            }
            Entry::ClassDef(name, modifiers, ..) if modifiers.contains(&Modifier::Local) => {
                Some(Arc::from(name.as_str()))
            }
            Entry::TypeAlias(name, ..) if module.local_type_aliases.contains(name) => {
                Some(Arc::from(name.as_str()))
            }
            _ => None,
        })
        .collect()
}

/// Record the body of each method declared in `entries`, at any depth.
fn collect_method_bodies(entries: &[Entry], out: &mut HashMap<usize, std::sync::Weak<Expr>>) {
    for entry in entries {
        match entry {
            Entry::Property(prop) => {
                if prop.is_method
                    && let Some(Expr::Lambda(_, body)) = &prop.value
                {
                    out.insert(Arc::as_ptr(body) as usize, Arc::downgrade(body));
                }
                if let Some(value) = &prop.value {
                    collect_method_bodies_in(value, out);
                }
                if let Some(body) = &prop.body {
                    collect_method_bodies(body, out);
                }
            }
            Entry::ClassDef(_, _, _, body) => collect_method_bodies(body, out),
            Entry::ForGenerator(generator) => collect_method_bodies(&generator.body, out),
            Entry::WhenGenerator(generator) => {
                collect_method_bodies(&generator.body, out);
                if let Some(body) = &generator.else_body {
                    collect_method_bodies(body, out);
                }
            }
            Entry::DynProperty(key, value) | Entry::Predicate(key, value) => {
                collect_method_bodies_in(key, out);
                collect_method_bodies_in(value, out);
            }
            Entry::Spread(expr) | Entry::Elem(expr) => collect_method_bodies_in(expr, out),
            Entry::TypeAlias(..) => {}
        }
    }
}

/// [`collect_method_bodies`] for the object bodies inside `expr`.
fn collect_method_bodies_in(expr: &Expr, out: &mut HashMap<usize, std::sync::Weak<Expr>>) {
    match expr {
        Expr::New(_, body, _) | Expr::InferredNew(_, body) | Expr::ObjectBody(body) => {
            collect_method_bodies(body, out);
        }
        Expr::Field(inner, _)
        | Expr::NullSafeField(inner, _)
        | Expr::Is(inner, _)
        | Expr::As(inner, _)
        | Expr::Checked(inner, _)
        | Expr::Unop(_, inner)
        | Expr::Throw(inner)
        | Expr::Trace(inner, _)
        | Expr::Constraint(inner, _, _)
        | Expr::TemplateLocals(_, inner) => collect_method_bodies_in(inner, out),
        Expr::Lambda(_, body) => collect_method_bodies_in(body, out),
        Expr::Index(a, b) | Expr::Binop(_, a, b) | Expr::Let(_, a, b) => {
            collect_method_bodies_in(a, out);
            collect_method_bodies_in(b, out);
        }
        Expr::If(a, b, c) => {
            collect_method_bodies_in(a, out);
            collect_method_bodies_in(b, out);
            collect_method_bodies_in(c, out);
        }
        Expr::Call(callee, args) => {
            collect_method_bodies_in(callee, out);
            for arg in args {
                collect_method_bodies_in(arg, out);
            }
        }
        _ => {}
    }
}

/// A module's members as `compose_module_members` composes them, by name,
/// and the module's `local`s they read.
type ComposedMembers = (IndexMap<Name, Arc<Property>>, Vec<(Name, LocalBinding)>);

/// The members of `module` as a module that amends it evaluates them again:
/// `members` in order, each inherited one (`true`) composed with the body of
/// the module's own member of that name, and each own member reading the
/// module's `local`s as the amended module has them, which are returned too.
/// `super` in an own member stays this module's base.
fn compose_module_members<'a>(
    module: &Module,
    members: impl Iterator<Item = (&'a Arc<Property>, bool)>,
    inherited: &[Arc<Property>],
    body: &Body,
    scope: &Scope,
    type_sites: &HashMap<Name, Scope>,
    super_bound: bool,
) -> ComposedMembers {
    let amendable: HashSet<Name> = inherited
        .iter()
        .map(|prop| &**prop)
        .chain(body.iter().filter_map(|entry| match entry {
            Entry::Property(prop) => Some(&**prop),
            _ => None,
        }))
        .filter(|prop| !has_modifier(&prop.modifiers, Modifier::Local))
        .map(|prop| prop.name.clone())
        .collect();
    let locals = module_local_bindings(module, scope, &amendable);
    let template_locals = (!locals.is_empty()).then(|| LocalBindings(Arc::new(locals.clone())));
    let mut composed: IndexMap<Name, Arc<Property>> = IndexMap::new();
    for (prop, inherited) in members {
        let locals = (!inherited).then_some(template_locals.as_ref()).flatten();
        let own;
        let prop = match locals {
            Some(locals) => {
                own = with_type_locals(prop, locals);
                &own
            }
            None => prop,
        };
        let prop = match composed.get(&prop.name) {
            Some(base) => {
                compose_amended_object(base, prop, locals, type_sites.get(&prop.name), scope)
            }
            None => match (&prop.value, &prop.body, locals) {
                (Some(value), _, Some(_)) => Arc::new(Property {
                    value: Some(with_template_locals(locals, prop, value.clone())),
                    ..(**prop).clone()
                }),
                // A member written as a body amends a new `Dynamic`; one
                // that reads a `local` is built from that expression, so the
                // local is read as the amended module has it.
                (None, Some(body), Some(_)) if !prop.is_method => {
                    let value = Expr::New(None, body.clone(), Vec::new());
                    match with_template_locals(locals, prop, value) {
                        value @ Expr::TemplateLocals(..) => Arc::new(Property {
                            value: Some(value),
                            body: None,
                            ..(**prop).clone()
                        }),
                        _ => prop.clone(),
                    }
                }
                _ => prop.clone(),
            },
        };
        // `super` in this module's own member is its base, whichever
        // module re-evaluates the member later.
        let prop = match (&prop.value, scope.get("super")) {
            (Some(value), Some(base))
                if !inherited
                    && super_bound
                    && matches!(base, Value::Object(..))
                    && !composed.contains_key(&prop.name)
                    && property_reads_module_super(&prop) =>
            {
                let bindings = LocalBindings(Arc::new(vec![(
                    nm("super"),
                    LocalBinding::Value(base.clone()),
                )]));
                Arc::new(Property {
                    value: Some(Expr::TemplateLocals(bindings, Box::new(value.clone()))),
                    ..(*prop).clone()
                })
            }
            _ => prop,
        };
        composed.insert(prop.name.clone(), prop);
    }
    (composed, locals)
}
