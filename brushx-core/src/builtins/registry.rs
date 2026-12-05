//! The builtins registered with a shell.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    HostCommandEntry, HostCommandRegistration, HostCommandRegistrationError, Registration,
    host::{HostBuiltin, RegisteredHostCommand},
};
use crate::extensions;

/// The builtins registered with a shell, by name; see
/// [`Shell::builtins`](crate::Shell::builtins) and
/// [`Shell::builtins_mut`](crate::Shell::builtins_mut).
///
/// How it stores them is private, so that can change without breaking
/// anyone. A clone (as a subshell's) is independent of the registry it was
/// cloned from: registering, enabling or disabling a builtin in one doesn't
/// change the other.
#[derive(Clone, Default)]
pub struct Registry<SE: extensions::ShellExtensions> {
    registrations: HashMap<String, Registration<SE>>,
    host_groups: HashSet<HostCommandRegistration>,
}

impl<SE: extensions::ShellExtensions> Registry<SE> {
    /// Returns the builtin registered under `name`, if any. It may be disabled
    /// (see [`Registration::is_enabled`]).
    ///
    /// # Arguments
    ///
    /// * `name` - The builtin's name.
    pub fn get(&self, name: &str) -> Option<&Registration<SE>> {
        self.registrations.get(name)
    }

    /// Returns the builtin registered under `name`, if any, to change it (to
    /// enable or disable it, say).
    ///
    /// # Arguments
    ///
    /// * `name` - The builtin's name.
    pub fn get_mut(&mut self, name: &str) -> Option<&mut Registration<SE>> {
        self.registrations.get_mut(name)
    }

    /// Registers a builtin under `name`, replacing any registered under it.
    ///
    /// The registration replaced is gone with all it said about the builtin:
    /// a special builtin replaced by a registration made without
    /// [`Registration::special`] is no longer special.
    ///
    /// # Arguments
    ///
    /// * `name` - The builtin's name.
    /// * `registration` - The builtin's registration.
    pub fn register(&mut self, name: impl Into<String>, registration: Registration<SE>) {
        self.registrations.insert(name.into(), registration);
    }

    /// Registers a builtin under `name` unless one is registered under it
    /// already, which is left as it is.
    ///
    /// # Arguments
    ///
    /// * `name` - The builtin's name.
    /// * `registration` - The builtin's registration.
    pub fn register_if_absent(&mut self, name: impl Into<String>, registration: Registration<SE>) {
        self.registrations
            .entry(name.into())
            .or_insert(registration);
    }

    /// Registers a group of host builtins. A conflict leaves all existing
    /// registrations intact. A subshell receives its own copy of this registry.
    pub fn register_host_commands(
        &mut self,
        commands: Vec<HostCommandEntry<SE>>,
    ) -> Result<HostCommandRegistration, HostCommandRegistrationError> {
        static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
        let owner = HostCommandRegistration(NEXT_OWNER.fetch_add(1, Ordering::Relaxed));
        self.install_host_commands(owner, commands)?;
        self.host_groups.insert(owner);
        Ok(owner)
    }

    /// Replaces a group as one operation. Commands of an earlier registration
    /// under the same names remain protected, including disabled builtins.
    pub fn replace_host_commands(
        &mut self,
        owner: HostCommandRegistration,
        commands: Vec<HostCommandEntry<SE>>,
    ) -> Result<(), HostCommandRegistrationError> {
        if !self.host_groups.contains(&owner) {
            return Err(HostCommandRegistrationError::UnknownRegistration);
        }
        self.install_host_commands(owner, commands)
    }

    /// Revokes a group, removing only commands still owned by it.
    pub fn unregister_host_commands(&mut self, owner: HostCommandRegistration) -> bool {
        if !self.host_groups.remove(&owner) {
            return false;
        }
        self.registrations
            .retain(|_, entry| !is_owned_by(entry, owner));
        true
    }

    fn install_host_commands(
        &mut self,
        owner: HostCommandRegistration,
        commands: Vec<HostCommandEntry<SE>>,
    ) -> Result<(), HostCommandRegistrationError> {
        let mut names = HashSet::new();
        for command in &commands {
            if command.name.is_empty() || command.name.contains('\0') {
                return Err(HostCommandRegistrationError::InvalidName(
                    command.name.clone(),
                ));
            }
            if !names.insert(command.name.as_str())
                || self
                    .registrations
                    .get(&command.name)
                    .is_some_and(|entry| !is_owned_by(entry, owner))
            {
                return Err(HostCommandRegistrationError::Conflict(command.name.clone()));
            }
        }

        // Keep enable/disable state on same-name replacements. Discard any old
        // members omitted by the owner and leave other registrations alone.
        self.registrations
            .retain(|name, entry| !is_owned_by(entry, owner) || names.contains(name.as_str()));
        for command in commands {
            let mut registration = Registration::of::<HostBuiltin>();
            if let Some(old) = self.registrations.get(&command.name) {
                registration.set_enabled(old.is_enabled());
            }
            registration.host = Some(std::sync::Arc::new(RegisteredHostCommand {
                owner,
                execute: command.execute,
            }));
            self.registrations.insert(command.name, registration);
        }

        Ok(())
    }

    /// Iterates over registered names in unspecified order, including disabled builtins.
    pub fn names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.registrations.keys().map(String::as_str)
    }

    /// Returns the registered builtins with their names, enabled or not, in
    /// order of name (by byte value, so `.`, `:` and `[` come before letters).
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Registration<SE>)> {
        // Stored unordered, for fast lookup by name; listing them is rare
        // enough that sorting each time costs nothing that matters.
        let mut entries: Vec<_> = self
            .registrations
            .iter()
            .map(|(name, registration)| (name.as_str(), registration))
            .collect();
        entries.sort_unstable_by_key(|(name, _)| *name);
        entries.into_iter()
    }
}

fn is_owned_by<SE: extensions::ShellExtensions>(
    entry: &Registration<SE>,
    owner: HostCommandRegistration,
) -> bool {
    entry
        .host
        .as_ref()
        .is_some_and(|entry| entry.owner == owner)
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn, reason = "assertions in fallible tests")]
mod tests {
    use super::*;
    use crate::builtins::{
        Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError,
    };
    use crate::{ExecutionContext, ExecutionResult, extensions::DefaultShellExtensions};

    /// A builtin that does nothing; registrations of it differ only in what
    /// they say about it.
    struct Nothing;

    impl ParseArgs for Nothing {
        fn content(
            name: &str,
            _content_type: ContentType,
            _options: &ContentOptions,
        ) -> Result<String, crate::Error> {
            Ok(format!("{name}\n"))
        }

        fn parse(_invocation: Invocation<'_>) -> Result<Self, UsageError> {
            Ok(Self)
        }
    }

    impl<SE: extensions::ShellExtensions> Builtin<SE> for Nothing {
        type Error = crate::Error;

        #[allow(
            clippy::unused_async_trait_impl,
            reason = "the trait's method is async; this one has nothing to wait for"
        )]
        async fn execute(
            self,
            _context: ExecutionContext<'_, SE>,
        ) -> Result<ExecutionResult, Self::Error> {
            Ok(ExecutionResult::success())
        }
    }

    type TestRegistry = Registry<DefaultShellExtensions>;

    fn plain() -> Registration<DefaultShellExtensions> {
        Registration::of::<Nothing>()
    }

    fn special() -> Registration<DefaultShellExtensions> {
        Registration::of::<Nothing>().special()
    }

    fn names(registry: &TestRegistry) -> Vec<&str> {
        registry.iter().map(|(name, _)| name).collect()
    }

    #[test]
    fn an_empty_registry_finds_nothing() {
        let mut registry = TestRegistry::default();
        assert!(registry.get("x").is_none());
        assert!(registry.get_mut("x").is_none());
        assert_eq!(registry.iter().count(), 0);
    }

    #[test]
    fn a_registered_builtin_is_found_by_its_name_alone() {
        let mut registry = TestRegistry::default();
        registry.register("x", special());
        assert!(registry.get("x").is_some_and(Registration::is_special));
        assert!(registry.get("X").is_none());
        assert!(registry.get("x ").is_none());
    }

    #[test]
    fn register_replaces_what_was_registered() {
        let mut registry = TestRegistry::default();
        registry.register("x", special());
        registry.register("x", plain());
        assert!(registry.get("x").is_some_and(|r| !r.is_special()));
        assert_eq!(names(&registry), ["x"]);
    }

    #[test]
    fn register_if_absent_keeps_what_was_registered() {
        let mut registry = TestRegistry::default();
        registry.register_if_absent("x", special());
        assert!(registry.get("x").is_some_and(Registration::is_special));

        registry.register_if_absent("x", plain());
        assert!(registry.get("x").is_some_and(Registration::is_special));
        assert_eq!(names(&registry), ["x"]);
    }

    #[test]
    fn a_builtin_is_disabled_and_enabled_through_its_registration() {
        let mut registry = TestRegistry::default();
        registry.register("x", plain());
        registry.register("y", plain());

        registry
            .get_mut("x")
            .into_iter()
            .for_each(|r| r.set_enabled(false));
        assert!(registry.get("x").is_some_and(|r| !r.is_enabled()));
        assert!(registry.get("y").is_some_and(Registration::is_enabled));
        // A disabled builtin is still listed.
        assert_eq!(names(&registry), ["x", "y"]);

        registry
            .get_mut("x")
            .into_iter()
            .for_each(|r| r.set_enabled(true));
        assert!(registry.get("x").is_some_and(Registration::is_enabled));
    }

    #[test]
    fn builtins_are_listed_in_order_of_name() {
        let mut registry = TestRegistry::default();
        for name in ["wait", "[", "alias", ":", "echo", ".", "Z", "a"] {
            registry.register(name, plain());
        }
        assert_eq!(
            names(&registry),
            [".", ":", "Z", "[", "a", "alias", "echo", "wait"]
        );
    }

    #[test]
    fn a_clone_changes_independently() {
        let mut registry = TestRegistry::default();
        registry.register("x", plain());

        let mut copy = registry.clone();
        copy.get_mut("x")
            .into_iter()
            .for_each(|r| r.set_enabled(false));
        copy.register("y", plain());

        assert!(registry.get("x").is_some_and(Registration::is_enabled));
        assert_eq!(names(&registry), ["x"]);
        assert_eq!(names(&copy), ["x", "y"]);
    }

    fn host(name: &str, status: u8) -> HostCommandEntry<DefaultShellExtensions> {
        HostCommandEntry {
            name: name.to_owned(),
            execute: std::sync::Arc::new(move |_, _| {
                Box::pin(std::future::ready(Ok(
                    crate::builtins::HostCommandOutcome::Completed(ExecutionResult::new(status)),
                )))
            }),
        }
    }

    #[test]
    fn host_replacement_is_atomic_and_revocation_respects_ownership()
    -> Result<(), HostCommandRegistrationError> {
        let mut registry = TestRegistry::default();
        registry.register("existing", special());
        let owner = registry.register_host_commands(vec![host("call", 7)])?;
        assert_eq!(
            registry.replace_host_commands(owner, vec![host("extra", 0), host("existing", 0)]),
            Err(HostCommandRegistrationError::Conflict(
                "existing".to_owned()
            )),
        );
        assert_eq!(names(&registry), ["call", "existing"]);

        registry
            .get_mut("call")
            .into_iter()
            .for_each(|entry| entry.set_enabled(false));
        registry.replace_host_commands(owner, vec![host("call", 8), host("extra", 0)])?;
        assert_eq!(names(&registry), ["call", "existing", "extra"]);
        assert!(
            registry
                .get("call")
                .is_some_and(|entry| !entry.is_enabled())
        );

        let mut subshell = registry.clone();
        registry.register("call", special());
        assert!(registry.unregister_host_commands(owner));
        assert_eq!(names(&registry), ["call", "existing"]);
        assert!(registry.get("call").is_some_and(Registration::is_special));
        assert!(subshell.get("extra").is_some());
        assert!(subshell.unregister_host_commands(owner));

        let next = registry.register_host_commands(vec![host("extra", 99)])?;
        assert_ne!(owner, next);
        assert!(!registry.unregister_host_commands(owner));
        assert!(registry.get("extra").is_some());
        Ok(())
    }

    #[tokio::test]
    async fn runtime_builtin_obeys_shell_state_and_subshell_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{Shell, ShellVariable, SourceInfo};

        #[derive(Clone, Default)]
        struct Invocations(u32);

        let mut shell = Shell::builder()
            .profile(crate::ProfileLoadBehavior::Skip)
            .rc(crate::RcLoadBehavior::Skip)
            .build()
            .await?;
        let start = shell.working_dir().to_path_buf();
        let nested = tempfile::tempdir()?;
        let target = nested.path().to_path_buf();
        shell
            .builtins_mut()
            .register_host_commands(vec![HostCommandEntry {
                name: "change".to_owned(),
                execute: std::sync::Arc::new(move |mut context, args| {
                    let target = target.clone();
                    Box::pin(async move {
                        let counter = context.state_mut::<Invocations>();
                        counter.0 += 1;
                        let count = counter.0;
                        let value = args
                            .into_iter()
                            .next()
                            .map_or_else(String::new, String::from);
                        context.shell.set_env_global(
                            "HOST_STATE",
                            ShellVariable::new(format!("{count}/{value}")),
                        )?;
                        context.shell.set_working_dir(target)?;
                        Ok(crate::builtins::HostCommandOutcome::Completed(
                            ExecutionResult::new(7),
                        ))
                    })
                }),
            }])?;
        let params = shell.default_exec_params();
        let source = SourceInfo::from("host builtin test");

        let result = shell
            .run_string(r#"word="two words"; (change "$word")"#, &source, &params)
            .await?;
        assert_eq!(u8::from(result.exit_code), 7);
        assert_eq!(shell.working_dir(), start);
        assert!(shell.env_str("HOST_STATE").is_none());

        let result = shell
            .run_string(r#"change "$word""#, &source, &params)
            .await?;
        assert_eq!(u8::from(result.exit_code), 7);
        assert_eq!(shell.working_dir(), nested.path());
        assert_eq!(shell.env_str("HOST_STATE").as_deref(), Some("1/two words"));
        Ok(())
    }
}
