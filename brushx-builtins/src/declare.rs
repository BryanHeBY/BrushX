use itertools::Itertools;
use std::{borrow::Cow, io::Write, sync::LazyLock};

use brushx_core::{
    ErrorKind, ExecutionResult, builtins,
    env::{self, EnvironmentLookup, EnvironmentScope},
    parser::ast,
    variables::{
        self, ArrayLiteral, ShellValue, ShellValueLiteral, ShellValueUnsetType, ShellVariable,
        ShellVariableUpdateTransform,
    },
};

/// Display or update variables and their attributes.
#[derive(Default, winnow_args::Args)]
#[arg(
    usage = "declare [OPTIONS] [DECLARATIONS]...",
    plus_options,
    disable_help_short,
    disable_version_flag,
    disable_help_subcommand
)]
pub(crate) struct DeclareCommand {
    /// Constrain to function names or definitions.
    #[arg(short = 'f', plus = 'f')]
    function_options: Vec<bool>,

    /// Constrain to function names only.
    #[arg(short = 'F', plus = 'F')]
    function_name_options: Vec<bool>,

    /// Create global variable, if applicable.
    #[arg(short = 'g', plus = 'g')]
    global_options: Vec<bool>,

    /// When creating a local variable that shadows another variable of the same name,
    /// then initialize it with the contents and attributes of the variable being shadowed.
    #[arg(short = 'I', plus = 'I')]
    inherit_options: Vec<bool>,

    /// Display each item's attributes and values.
    #[arg(short = 'p', plus = 'p')]
    print_options: Vec<bool>,

    /// Make the variable an indexed array.
    #[arg(short = 'a', plus = 'a')]
    make_indexed_array: Vec<bool>,

    /// Make the variable an associative array.
    #[arg(short = 'A', plus = 'A')]
    make_associative_array: Vec<bool>,

    /// Enable capitalize-on-assignment for the variable.
    #[arg(short = 'c', plus = 'c')]
    capitalize_value_on_assignment: Vec<bool>,

    /// Mark the variable as integer-typed.
    #[arg(short = 'i', plus = 'i')]
    make_integer: Vec<bool>,

    /// Enable lowercase-on-assignment for the variable.
    #[arg(short = 'l', plus = 'l')]
    lowercase_value_on_assignment: Vec<bool>,

    /// Mark the variable as a name reference.
    #[arg(short = 'n', plus = 'n')]
    make_nameref: Vec<bool>,

    /// Mark the variable as read-only.
    #[arg(short = 'r', plus = 'r')]
    make_readonly: Vec<bool>,

    /// Enable tracing for the variable.
    #[arg(short = 't', plus = 't')]
    make_traced: Vec<bool>,

    /// Enable uppercase-on-assignment for the variable.
    #[arg(short = 'u', plus = 'u')]
    uppercase_value_on_assignment: Vec<bool>,

    /// Mark the variable for export.
    #[arg(short = 'x', plus = 'x')]
    make_exported: Vec<bool>,

    //
    // Declarations
    //
    // N.B. These are skipped by winnow-args, but filled in by `impl_parse_args!`.
    #[arg(skip)]
    declarations: Vec<brushx_core::CommandArg>,
}

brushx_winnow_args_adapter::impl_parse_args!(DeclareCommand, declarations = declarations);

/// The change an attribute's `-X` (`true`) and `+X` (`false`) options make:
/// `+X` wins wherever it is given.
fn change(options: &[bool]) -> Option<bool> {
    if options.contains(&false) {
        Some(false)
    } else if options.contains(&true) {
        Some(true)
    } else {
        None
    }
}

#[derive(Clone, Copy)]
enum DeclareVerb {
    Declare,
    Local,
    Readonly,
}

impl<SE: brushx_core::ShellExtensions> builtins::Builtin<SE> for DeclareCommand {
    type Error = brushx_core::Error;

    async fn execute(
        self,
        mut context: brushx_core::ExecutionContext<'_, SE>,
    ) -> Result<brushx_core::ExecutionResult, Self::Error> {
        let verb = match context.command_name.as_str() {
            "local" => DeclareVerb::Local,
            "readonly" => DeclareVerb::Readonly,
            _ => DeclareVerb::Declare,
        };

        if matches!(verb, DeclareVerb::Local) && !context.shell.has_local_variable_scope() {
            writeln!(context.stderr(), "can only be used in a function")?;
            return Ok(ExecutionResult::general_error());
        }

        let mut result = ExecutionResult::success();
        if !self.declarations.is_empty() {
            if !self.functions_only()
                && !self.print_attributes()
                && let Some(flag) = self.conflicting_array_flag()
            {
                return self.reject_conflicting_array_flags(&mut context, verb, flag);
            }
            for declaration in &self.declarations {
                let succeeded = if self.print_attributes() && !matches!(verb, DeclareVerb::Readonly)
                {
                    self.try_display_declaration(&context, declaration, verb)?
                } else if self.functions_only() {
                    self.process_function_declaration(&mut context, declaration, verb)?
                } else {
                    self.process_declaration(&mut context, declaration, verb)?
                };
                if !succeeded {
                    result = ExecutionResult::general_error();
                }
            }
        } else {
            let attributes = self.requested_attributes();
            // Display matching declarations from the variable environment.
            if !self.functions_only() || matches!(verb, DeclareVerb::Local) {
                self.display_matching_env_declarations(&context, verb, &attributes)?;
            }

            // Do the same for functions.
            if !matches!(verb, DeclareVerb::Local)
                && (self.functions_only()
                    || (matches!(verb, DeclareVerb::Declare)
                        && !self.print_attributes()
                        && attributes.is_empty()))
            {
                self.display_matching_functions(&context, verb, &attributes)?;
            }
        }

        Ok(result)
    }
}

impl DeclareCommand {
    fn functions_only(&self) -> bool {
        self.function_options.contains(&true) || self.function_names_only()
    }

    fn function_names_only(&self) -> bool {
        self.function_name_options.contains(&true)
    }

    const fn print_attributes(&self) -> bool {
        // Both -p and +p request the declaration form.
        !self.print_options.is_empty()
    }

    fn conflicting_array_flag(&self) -> Option<char> {
        let indexed = self.make_indexed_array.contains(&true);
        let associative = self.make_associative_array.contains(&true);
        if indexed && (associative || self.make_indexed_array.contains(&false)) {
            Some('a')
        } else if associative && self.make_associative_array.contains(&false) {
            Some('A')
        } else {
            None
        }
    }

    fn reject_conflicting_array_flags(
        &self,
        context: &mut brushx_core::ExecutionContext<'_, impl brushx_core::ShellExtensions>,
        verb: DeclareVerb,
        flag: char,
    ) -> Result<ExecutionResult, brushx_core::Error> {
        // Bash has already assigned unquoted compound arrays when the builtin
        // reports this option conflict. Other operands and attributes are untouched.
        let associative = self.make_associative_array.contains(&true);
        let compound = Self {
            global_options: self.global_options.clone(),
            make_associative_array: if associative { vec![true] } else { vec![] },
            make_indexed_array: if associative { vec![] } else { vec![true] },
            ..Self::default()
        };
        for declaration in self.declarations.iter().filter(|declaration| {
            matches!(declaration, brushx_core::CommandArg::Assignment(assignment)
                if matches!(assignment.value, ast::AssignmentValue::Array(_)))
        }) {
            compound.process_declaration(context, declaration, verb)?;
        }

        writeln!(
            context.stderr(),
            "{}: -{flag}: invalid option",
            context.command_name
        )?;
        Ok(brushx_core::ExecutionExitCode::InvalidUsage.into())
    }

    fn try_display_declaration(
        &self,
        context: &brushx_core::ExecutionContext<'_, impl brushx_core::ShellExtensions>,
        declaration: &brushx_core::CommandArg,
        verb: DeclareVerb,
    ) -> Result<bool, brushx_core::Error> {
        let name = match declaration {
            brushx_core::CommandArg::String(s) => s,
            brushx_core::CommandArg::Assignment(_) => {
                writeln!(
                    context.stderr(),
                    "{}: {declaration}: not found",
                    context.command_name
                )?;
                return Ok(false);
            }
        };

        let lookup = if matches!(verb, DeclareVerb::Local) {
            EnvironmentLookup::OnlyInCurrent(EnvironmentScope::Local)
        } else {
            EnvironmentLookup::Anywhere
        };

        if self.functions_only() {
            if let Some(func_registration) = context.shell.funcs().get(name) {
                if self.function_names_only() && !self.print_attributes() {
                    writeln!(context.stdout(), "{name}")?;
                } else {
                    write_function_declaration(
                        context,
                        name,
                        func_registration,
                        self.function_names_only(),
                        self.print_attributes(),
                    )?;
                }
                Ok(true)
            } else {
                // For some reason, bash does not print an error message in this case.
                Ok(false)
            }
        } else if let Some(variable) = context.shell.env().get_using_policy(name, lookup) {
            let resolved_value = variable.resolve_value(context.shell);
            let flags = variable.attribute_flags_for_value(&resolved_value);
            Self::write_variable_declaration(context, name, &flags, &resolved_value, verb)?;
            Ok(true)
        } else {
            writeln!(
                context.stderr(),
                "{}: {name}: not found",
                context.command_name
            )?;
            Ok(false)
        }
    }

    /// With named functions, attribute options can update the registration
    /// and suppress definition output unless -p was given.
    fn apply_function_attributes(
        &self,
        context: &mut brushx_core::ExecutionContext<'_, impl brushx_core::ShellExtensions>,
        declaration: &brushx_core::CommandArg,
        verb: DeclareVerb,
    ) -> Result<bool, brushx_core::Error> {
        for (flag, options) in self.attribute_options() {
            if !matches!(flag, 'r' | 't' | 'x') && options.contains(&true) {
                writeln!(
                    context.stderr(),
                    "{}: -{flag}: invalid option",
                    context.command_name
                )?;
                return Ok(false);
            }
        }
        let name = declaration.to_string();
        let readonly = matches!(verb, DeclareVerb::Readonly);

        let Some(func) = context.shell.func_mut(&name) else {
            if readonly {
                writeln!(
                    context.stderr(),
                    "{}: {name}: not a function",
                    context.command_name
                )?;
            }
            return Ok(false);
        };

        let readonly_change = change(&self.make_readonly);
        if readonly_change == Some(false) && func.is_readonly() {
            writeln!(
                context.stderr(),
                "{}: {name}: readonly function",
                context.command_name
            )?;
            return Ok(false);
        }
        if readonly || readonly_change == Some(true) {
            func.set_readonly();
        }

        match change(&self.make_exported) {
            Some(true) => func.export(),
            Some(false) => func.unexport(),
            None => (),
        }

        if let Some(traced) = change(&self.make_traced) {
            func.set_traced(traced);
        }

        Ok(true)
    }

    fn process_function_declaration(
        &self,
        context: &mut brushx_core::ExecutionContext<'_, impl brushx_core::ShellExtensions>,
        declaration: &brushx_core::CommandArg,
        verb: DeclareVerb,
    ) -> Result<bool, brushx_core::Error> {
        let has_attribute_options = self
            .attribute_options()
            .iter()
            .any(|(_, options)| !options.is_empty());
        if matches!(verb, DeclareVerb::Readonly)
            || has_attribute_options
            || self.function_options.contains(&false)
            || self.function_name_options.contains(&false)
        {
            self.apply_function_attributes(context, declaration, verb)
        } else {
            self.try_display_declaration(context, declaration, verb)
        }
    }

    fn process_declaration(
        &self,
        context: &mut brushx_core::ExecutionContext<'_, impl brushx_core::ShellExtensions>,
        declaration: &brushx_core::CommandArg,
        verb: DeclareVerb,
    ) -> Result<bool, brushx_core::Error> {
        let create_var_local = !self.global_options.contains(&true)
            && (matches!(verb, DeclareVerb::Local)
                || (matches!(verb, DeclareVerb::Declare)
                    && context.shell.has_local_variable_scope()));

        // Extract the variable name and the initial value being assigned (if any).
        let (name, assigned_index, initial_value, name_is_array, append) =
            Self::declaration_to_name_and_value(declaration)?;

        // Special-case: `local -`
        if name == "-" && matches!(verb, DeclareVerb::Local) {
            // TODO(local): `local -` allows shadowing the current `set` options (i.e., $-), with
            // subsequent updates getting discarded when the current local scope is popped.
            tracing::warn!("not yet implemented: local -");
            return Ok(true);
        }

        // Make sure it's a valid name.
        if !env::valid_variable_name(name.as_str()) {
            writeln!(
                context.stderr(),
                "{}: `{name}': not a valid identifier",
                context.command_name
            )?;
            return Ok(false);
        }

        // Bash treats explicitly subscripted operands as array assignments in
        // the visible scope even when the declaration specifies -g.
        let lookup = if self.global_options.contains(&true) && assigned_index.is_none() {
            EnvironmentLookup::OnlyInGlobal
        } else if create_var_local {
            EnvironmentLookup::OnlyInCurrent(EnvironmentScope::Local)
        } else {
            EnvironmentLookup::Anywhere
        };

        // `local -I x[=v]` / `declare -I` (bash 5.0+): the new local inherits
        // value and attributes from the nearest same-name variable in an
        // enclosing scope instead of starting unset; `+=` appends to the
        // inherited value. With no same-name variable anywhere, fall through
        // to ordinary creation.
        if !self.inherit_options.is_empty()
            && create_var_local
            && let Some(mut var) = context.shell.env().get(&name).map(|(_, var)| var.clone())
        {
            self.initialize_variable(
                &mut var,
                initial_value,
                append || assigned_index.is_some(),
                context.shell.options().export_variables_on_modification,
                verb,
            )?;
            context
                .shell
                .env_mut()
                .add(name, var, EnvironmentScope::Local)?;
            return Ok(true);
        }

        // Look up the variable.
        if let Some(var) = context
            .shell
            .env_mut()
            .get_mut_using_policy(name.as_str(), lookup)
        {
            let compound = assigned_index.is_none()
                && matches!(initial_value, Some(ShellValueLiteral::Array(_)));
            let compound_creates_indexed =
                compound && !var.value().is_array() && !self.make_associative_array.contains(&true);
            if self.removes_array_type(var.value())
                || (compound_creates_indexed && self.make_indexed_array.contains(&false))
            {
                // An unquoted compound assignment happens before Bash tries to
                // remove the attribute. Scalar and element assignments do not.
                if compound && let Some(value) = initial_value {
                    var.assign(value, append)?;
                }
                return Self::array_removal_error(context, &name);
            }
            self.update_existing_variable(
                var,
                initial_value,
                append || assigned_index.is_some(),
                verb,
            )?;
        } else {
            let mut var = ShellVariable::new(ShellValue::Unset(self.unset_type(name_is_array)));
            let scope = if create_var_local {
                EnvironmentScope::Local
            } else {
                EnvironmentScope::Global
            };
            if self.removes_array_type(var.value()) {
                if let Some(value) = initial_value {
                    let value = if assigned_index.is_some() {
                        ShellValueLiteral::Array(ArrayLiteral::new(Vec::new()))
                    } else {
                        value
                    };
                    var.assign(value, append)?;
                }
                context.shell.env_mut().add(&name, var, scope)?;
                return Self::array_removal_error(context, &name);
            }
            self.initialize_variable(
                &mut var,
                initial_value,
                append,
                context.shell.options().export_variables_on_modification,
                verb,
            )?;
            context.shell.env_mut().add(name, var, scope)?;
        }

        Ok(true)
    }

    fn unset_type(&self, name_is_array: bool) -> ShellValueUnsetType {
        if self.make_associative_array.contains(&true) {
            ShellValueUnsetType::AssociativeArray
        } else if self.make_indexed_array.contains(&true) || name_is_array {
            ShellValueUnsetType::IndexedArray
        } else {
            ShellValueUnsetType::Untyped
        }
    }

    fn update_existing_variable(
        &self,
        variable: &mut ShellVariable,
        initial_value: Option<ShellValueLiteral>,
        append: bool,
        verb: DeclareVerb,
    ) -> Result<(), brushx_core::Error> {
        // A bare `readonly -a name` doesn't retype an existing variable.
        if !matches!(verb, DeclareVerb::Readonly) || initial_value.is_some() {
            if self.make_associative_array.contains(&true) {
                variable.convert_to_associative_array()?;
            }
            if self.make_indexed_array.contains(&true) {
                variable.convert_to_indexed_array()?;
            }
        }
        self.initialize_variable(variable, initial_value, append, false, verb)
    }

    fn initialize_variable(
        &self,
        variable: &mut ShellVariable,
        initial_value: Option<ShellValueLiteral>,
        append: bool,
        allexport: bool,
        verb: DeclareVerb,
    ) -> Result<(), brushx_core::Error> {
        self.apply_attributes_before_update(variable)?;
        if let Some(value) = initial_value {
            variable.assign(value, append)?;
        }
        if allexport && !variable.value().is_array() {
            variable.export();
        }
        self.apply_attributes_after_update(variable, verb)
    }

    fn removes_array_type(&self, value: &ShellValue) -> bool {
        (value.is_indexed_array() && self.make_indexed_array.contains(&false))
            || (value.is_associative_array() && self.make_associative_array.contains(&false))
    }

    fn array_removal_error(
        context: &brushx_core::ExecutionContext<'_, impl brushx_core::ShellExtensions>,
        name: &str,
    ) -> Result<bool, brushx_core::Error> {
        writeln!(
            context.stderr(),
            "{}: {name}: cannot destroy array variables in this way",
            context.command_name
        )?;
        Ok(false)
    }

    #[expect(clippy::type_complexity)]
    fn declaration_to_name_and_value(
        declaration: &brushx_core::CommandArg,
    ) -> Result<
        (
            String,
            Option<String>,
            Option<ShellValueLiteral>,
            bool,
            bool,
        ),
        brushx_core::Error,
    > {
        let name;
        let assigned_index;
        let initial_value;
        let name_is_array;
        let append;

        match declaration {
            brushx_core::CommandArg::String(s) => {
                // We need to handle the case of someone invoking `declare array[index]`.
                // In such case, we ignore the index and treat it as a declaration of
                // the array.
                #[allow(
                    clippy::unwrap_in_result,
                    clippy::unwrap_used,
                    reason = "regex is valid and should not fail"
                )]
                static ARRAY_AND_INDEX_RE: LazyLock<fancy_regex::Regex> =
                    LazyLock::new(|| fancy_regex::Regex::new(r"^(.*?)\[(.*?)\]$").unwrap());

                if let Some(captures) = ARRAY_AND_INDEX_RE.captures(s)? {
                    name = captures
                        .get(1)
                        .ok_or_else(|| {
                            brushx_core::ErrorKind::InternalError("declaration parse error".into())
                        })?
                        .as_str()
                        .to_owned();

                    assigned_index = captures.get(2).map(|m| m.as_str().to_owned());
                    name_is_array = true;
                } else {
                    name = s.clone();
                    assigned_index = None;
                    name_is_array = false;
                }
                initial_value = None;
                append = false;
            }
            brushx_core::CommandArg::Assignment(assignment) => {
                match &assignment.name {
                    ast::AssignmentName::VariableName(var_name) => {
                        name = var_name.to_owned();
                        assigned_index = None;
                    }
                    ast::AssignmentName::ArrayElementName(var_name, index) => {
                        if matches!(assignment.value, ast::AssignmentValue::Array(_)) {
                            return Err(ErrorKind::AssigningListToArrayMember.into());
                        }

                        name = var_name.to_owned();
                        assigned_index = Some(index.to_owned());
                    }
                }

                append = assignment.append;

                match &assignment.value {
                    ast::AssignmentValue::Scalar(s) => {
                        if let Some(index) = &assigned_index {
                            initial_value = Some(ShellValueLiteral::Array(ArrayLiteral::new(
                                vec![(Some(index.to_owned()), s.value.clone())],
                            )));
                            name_is_array = true;
                        } else {
                            initial_value = Some(ShellValueLiteral::Scalar(s.value.clone()));
                            name_is_array = false;
                        }
                    }
                    ast::AssignmentValue::Array(a) => {
                        initial_value = Some(ShellValueLiteral::Array(ArrayLiteral::new(
                            a.iter()
                                .map(|(i, v)| {
                                    (i.as_ref().map(|w| w.value.clone()), v.value.clone())
                                })
                                .collect(),
                        )));
                        name_is_array = true;
                    }
                }
            }
        }

        Ok((name, assigned_index, initial_value, name_is_array, append))
    }

    fn attribute_options(&self) -> [(char, &[bool]); 10] {
        [
            ('a', &self.make_indexed_array),
            ('A', &self.make_associative_array),
            ('c', &self.capitalize_value_on_assignment),
            ('i', &self.make_integer),
            ('l', &self.lowercase_value_on_assignment),
            ('n', &self.make_nameref),
            ('r', &self.make_readonly),
            ('t', &self.make_traced),
            ('u', &self.uppercase_value_on_assignment),
            ('x', &self.make_exported),
        ]
    }

    fn requested_attributes(&self) -> String {
        // Only a minus option selects an attribute for display. The plus form
        // can still clear that same attribute when names are supplied.
        self.attribute_options()
            .into_iter()
            .filter_map(|(flag, options)| options.contains(&true).then_some(flag))
            .collect()
    }

    fn matches_attributes(requested: &str, actual: &str) -> bool {
        // Array flags constrain the type. Among the other attributes, any match
        // is sufficient.
        if ['a', 'A']
            .into_iter()
            .any(|flag| requested.contains(flag) && !actual.contains(flag))
        {
            return false;
        }

        let mut attributes = requested
            .chars()
            .filter(|flag| !matches!(flag, 'a' | 'A'))
            .peekable();
        attributes.peek().is_none() || attributes.any(|flag| actual.contains(flag))
    }

    fn display_matching_env_declarations(
        &self,
        context: &brushx_core::ExecutionContext<'_, impl brushx_core::ShellExtensions>,
        verb: DeclareVerb,
        attributes: &str,
    ) -> Result<(), brushx_core::Error> {
        let local = matches!(verb, DeclareVerb::Local);
        let readonly = matches!(verb, DeclareVerb::Readonly);
        let iter_policy = if local {
            EnvironmentLookup::OnlyInCurrent(EnvironmentScope::Local)
        } else {
            EnvironmentLookup::Anywhere
        };
        let print_declarations =
            self.print_attributes() || !attributes.is_empty() || local || readonly;

        for (name, variable) in context
            .shell
            .env()
            .iter_using_policy(iter_policy)
            .filter(|(_, variable)| {
                variable.is_enumerable() && (!readonly || variable.is_readonly())
            })
            .sorted_by_key(|v| v.0)
        {
            let value = match variable.value() {
                ShellValue::Dynamic { .. } => Cow::Owned(variable.resolve_value(context.shell)),
                value => Cow::Borrowed(value),
            };
            if print_declarations {
                let flags = variable.attribute_flags_for_value(&value);
                if local && self.function_names_only() {
                    let flags = if flags.is_empty() { "-" } else { &flags };
                    writeln!(context.stdout(), "declare -{flags} {name}")?;
                } else if local || Self::matches_attributes(attributes, &flags) {
                    Self::write_variable_declaration(context, name, &flags, &value, verb)?;
                }
            } else if value.is_set() {
                writeln!(
                    context.stdout(),
                    "{name}={}",
                    value.format(variables::FormatStyle::Basic, context.shell)?
                )?;
            }
        }

        Ok(())
    }

    fn write_variable_declaration(
        context: &brushx_core::ExecutionContext<'_, impl brushx_core::ShellExtensions>,
        name: &str,
        flags: &str,
        value: &ShellValue,
        verb: DeclareVerb,
    ) -> Result<(), brushx_core::Error> {
        let separator = if value.is_set() { "=" } else { "" };
        let formatted = value.format(variables::FormatStyle::DeclarePrint, context.shell)?;
        if matches!(verb, DeclareVerb::Readonly) && context.shell.options().posix_mode {
            let array_option = if value.is_indexed_array() {
                " -a"
            } else if value.is_associative_array() {
                " -A"
            } else {
                ""
            };
            writeln!(
                context.stdout(),
                "readonly{array_option} {name}{separator}{formatted}"
            )?;
            return Ok(());
        }
        let flags = if flags.is_empty() { "-" } else { flags };
        writeln!(
            context.stdout(),
            "declare -{flags} {name}{separator}{formatted}"
        )?;
        Ok(())
    }

    fn display_matching_functions(
        &self,
        context: &brushx_core::ExecutionContext<'_, impl brushx_core::ShellExtensions>,
        verb: DeclareVerb,
        attributes: &str,
    ) -> Result<(), brushx_core::Error> {
        for (name, registration) in context.shell.funcs().iter().sorted_by_key(|v| v.0) {
            let readonly = matches!(verb, DeclareVerb::Readonly);
            if (readonly && !registration.is_readonly())
                || !Self::matches_attributes(attributes, registration.attribute_flags())
            {
                continue;
            }
            if readonly && context.shell.options().posix_mode {
                writeln!(context.stdout(), "readonly -f {name}")?;
            } else {
                write_function_declaration(
                    context,
                    name,
                    registration,
                    self.function_names_only(),
                    self.functions_only(),
                )?;
            }
        }

        Ok(())
    }

    #[expect(clippy::unnecessary_wraps)]
    fn apply_attributes_before_update(
        &self,
        var: &mut ShellVariable,
    ) -> Result<(), brushx_core::Error> {
        if let Some(value) = change(&self.make_integer) {
            if value {
                var.treat_as_integer();
            } else {
                var.unset_treat_as_integer();
            }
        }
        if let Some(value) = change(&self.capitalize_value_on_assignment) {
            if value {
                var.set_update_transform(ShellVariableUpdateTransform::Capitalize);
            } else if matches!(
                var.get_update_transform(),
                ShellVariableUpdateTransform::Capitalize
            ) {
                var.set_update_transform(ShellVariableUpdateTransform::None);
            }
        }
        if let Some(value) = change(&self.lowercase_value_on_assignment) {
            if value {
                var.set_update_transform(ShellVariableUpdateTransform::Lowercase);
            } else if matches!(
                var.get_update_transform(),
                ShellVariableUpdateTransform::Lowercase
            ) {
                var.set_update_transform(ShellVariableUpdateTransform::None);
            }
        }
        if let Some(value) = change(&self.make_nameref) {
            if value {
                var.treat_as_nameref();
            } else {
                var.unset_treat_as_nameref();
            }
        }
        if let Some(value) = change(&self.make_traced) {
            if value {
                var.enable_trace();
            } else {
                var.disable_trace();
            }
        }
        if let Some(value) = change(&self.uppercase_value_on_assignment) {
            if value {
                var.set_update_transform(ShellVariableUpdateTransform::Uppercase);
            } else if matches!(
                var.get_update_transform(),
                ShellVariableUpdateTransform::Uppercase
            ) {
                var.set_update_transform(ShellVariableUpdateTransform::None);
            }
        }
        if let Some(value) = change(&self.make_exported) {
            if value {
                var.export();
            } else {
                var.unexport();
            }
        }

        Ok(())
    }

    fn apply_attributes_after_update(
        &self,
        var: &mut ShellVariable,
        verb: DeclareVerb,
    ) -> Result<(), brushx_core::Error> {
        if matches!(verb, DeclareVerb::Readonly) {
            var.set_readonly();
        } else if let Some(value) = change(&self.make_readonly) {
            if value {
                var.set_readonly();
            } else {
                var.unset_readonly()?;
            }
        }

        Ok(())
    }
}

/// Print a function declaration and any attribute line that follows it.
pub(crate) fn write_function_declaration(
    context: &brushx_core::ExecutionContext<'_, impl brushx_core::ShellExtensions>,
    name: &str,
    registration: &brushx_core::functions::Registration,
    names_only: bool,
    print_attributes: bool,
) -> Result<(), brushx_core::Error> {
    let flags = registration.attribute_flags();
    if !names_only {
        writeln!(context.stdout(), "{}", registration.definition())?;
    }
    if names_only || (print_attributes && !flags.is_empty()) {
        writeln!(context.stdout(), "declare -f{flags} {name}")?;
    }
    Ok(())
}
