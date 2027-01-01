// SPDX-License-Identifier: MPL-2.0

//! Registered debug call sites and their effective state.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

#[doc(hidden)]
pub use inventory;

use crate::{
    code_patch::{self, StaticBranchHandle},
    log::{Level, LevelFilter},
    sync::Mutex,
};

/// Extracts the enclosing function path from the macro's local marker.
#[doc(hidden)]
pub const fn func_name<T>(_: &T) -> &'static str {
    const SUFFIX: &str = "::__marker";
    let name = core::any::type_name::<T>();
    let name_bytes = name.as_bytes();
    let suffix_bytes = SUFFIX.as_bytes();
    assert!(name_bytes.len() >= suffix_bytes.len());
    let start = name_bytes.len() - suffix_bytes.len();
    let mut i = 0;
    while i < suffix_bytes.len() {
        assert!(name_bytes[start + i] == suffix_bytes[i]);
        i += 1;
    }
    name.split_at(start).0
}

/// A logical debug call site. Machine-code instances are owned by the backend.
pub struct Descriptor {
    module: &'static str,
    file: &'static str,
    line: u32,
    func: &'static str,
    branch: Option<StaticBranchHandle>,
    enabled: AtomicBool,
}

impl Descriptor {
    /// Creates static call-site metadata for the logging macro.
    #[doc(hidden)]
    pub const fn new(
        module: &'static str,
        file: &'static str,
        line: u32,
        func: &'static str,
        branch: Option<StaticBranchHandle>,
    ) -> Self {
        Self {
            module,
            file,
            line,
            func,
            branch,
            enabled: AtomicBool::new(false),
        }
    }

    /// Returns the Rust module path.
    pub fn module(&self) -> &'static str {
        self.module
    }
    /// Returns the source path.
    pub fn file(&self) -> &'static str {
        self.file
    }
    /// Returns the source line.
    pub fn line(&self) -> u32 {
        self.line
    }
    /// Returns the containing Rust function, including its module path.
    pub fn func(&self) -> &'static str {
        self.func
    }
    /// Returns the committed effective state.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Checks a site that cannot use a patchable branch.
    #[doc(hidden)]
    pub fn software_enabled(&self) -> bool {
        if is_ready() {
            self.enabled()
        } else {
            crate::log::max_level().is_enabled(Level::Debug)
        }
    }
}

/// Compile-time selection of descriptors submitted by the logging macro.
#[doc(hidden)]
pub struct Registration(&'static [Descriptor]);

impl Registration {
    /// Creates a registration that may be empty for a non-Debug call.
    pub const fn new(sites: &'static [Descriptor]) -> Self {
        Self(sites)
    }
}

inventory::collect!(Registration);

/// Iterates over statically registered logical call sites.
pub fn descriptors() -> impl Iterator<Item = &'static Descriptor> {
    inventory::iter::<Registration>
        .into_iter()
        .flat_map(|registration| registration.0.iter())
}

/// An effective-state update for one logical call site.
pub struct Update {
    descriptor: &'static Descriptor,
    enabled: bool,
}

impl Update {
    /// Creates an effective-state request.
    pub fn new(descriptor: &'static Descriptor, enabled: bool) -> Self {
        Self {
            descriptor,
            enabled,
        }
    }
}

/// Errors returned before publication of a debug-state transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateError {
    /// Dynamic debugging is not initialized yet.
    Unavailable,
    /// Updating requires a sleepable task context.
    InvalidContext,
    /// The request references an unregistered or duplicate descriptor.
    InvalidDescriptor,
}

static READY: AtomicBool = AtomicBool::new(false);
static CONTROL: Mutex<Option<LevelUpdater>> = Mutex::new(None);
// Inventory is complete before initialization. Keep pointer ordering private to
// the control path so membership checks never scan the directory per update.
static DIRECTORY: spin::Once<Vec<&'static Descriptor>> = spin::Once::new();

fn is_registered(address: usize) -> bool {
    DIRECTORY.get().is_some_and(|directory| {
        directory
            .binary_search_by_key(&address, |site| core::ptr::from_ref(*site) as usize)
            .is_ok()
    })
}

/// Returns whether the registered directory has entered dynamic control.
pub fn is_ready() -> bool {
    READY.load(Ordering::Acquire)
}

/// Exclusive authority to commit the registered manager's logging policy.
pub struct PolicyHandle {
    _private: (),
}

impl PolicyHandle {
    /// Applies site changes and publishes an optional global level only on success.
    ///
    /// The manager must serialize rule changes and compute all affected sites
    /// using the new level. Do not hold locks used by logging or IRQ handlers.
    pub fn apply(&self, updates: &[Update], level: Option<LevelFilter>) -> Result<(), UpdateError> {
        if !is_ready() {
            return Err(UpdateError::Unavailable);
        }
        check_update_context()?;
        let _control = CONTROL.lock();
        apply_inner(updates)?;
        if let Some(level) = level {
            super::logger::commit_max_level(level);
        }
        Ok(())
    }
}

/// Rejects contexts that cannot participate in an update transaction.
pub fn check_update_context() -> Result<(), UpdateError> {
    if crate::IN_BOOTSTRAP_CONTEXT.load(Ordering::Relaxed)
        || crate::task::atomic_mode::is_atomic_mode()
        || !crate::irq::InterruptLevel::current().is_task_context()
        || crate::task::Task::current().is_none()
    {
        return Err(UpdateError::InvalidContext);
    }
    Ok(())
}

fn apply_inner(updates: &[Update]) -> Result<(), UpdateError> {
    let mut ordered: Vec<_> = updates.iter().collect();
    ordered.sort_unstable_by_key(|update| core::ptr::from_ref(update.descriptor) as usize);
    if ordered
        .windows(2)
        .any(|pair| core::ptr::eq(pair[0].descriptor, pair[1].descriptor))
        || ordered
            .iter()
            .any(|update| !is_registered(core::ptr::from_ref(update.descriptor) as usize))
    {
        return Err(UpdateError::InvalidDescriptor);
    }
    let patches: Vec<_> = updates
        .iter()
        .filter_map(|update| {
            let branch = update.descriptor.branch?;
            Some(if update.enabled {
                branch.set_enabled_patch()
            } else {
                branch.set_disabled_patch()
            })
        })
        .collect();
    if !patches.is_empty() {
        code_patch::apply_patches(patches);
    }
    for update in updates {
        update
            .descriptor
            .enabled
            .store(update.enabled, Ordering::Release);
    }
    Ok(())
}

/// Activates the registered sites from the first sleepable kernel task.
///
/// Until then, debug calls follow the global threshold. The inventory must
/// already be populated and SMP initialization complete.
pub fn init() {
    check_update_context().expect("dynamic debug requires a sleepable task");
    let _control = CONTROL.lock();
    if is_ready() {
        return;
    }
    DIRECTORY.call_once(|| {
        let mut directory: Vec<_> = descriptors().collect();
        directory.sort_unstable_by_key(|site| core::ptr::from_ref(*site) as usize);
        directory.dedup_by(|a, b| core::ptr::eq(*a, *b));
        directory
    });
    let enabled = crate::log::max_level().is_enabled(Level::Debug);
    let updates: Vec<_> = descriptors()
        .map(|site| Update::new(site, enabled))
        .collect();
    apply_inner(&updates).expect("initial dynamic debug state is invalid");
    READY.store(true, Ordering::Release);
}

/// Callback used to recompute rule-derived states when the global level changes.
pub type LevelUpdater = fn(LevelFilter) -> Result<(), UpdateError>;

/// Registers the kernel's rule manager during initialization.
///
/// Only the first registration receives the handle. Registration shares the
/// control lock with standalone updates so none can bypass the new manager.
pub fn register_level_updater(updater: LevelUpdater) -> Option<PolicyHandle> {
    let mut manager = CONTROL.lock();
    if manager.is_some() {
        return None;
    }
    *manager = Some(updater);
    Some(PolicyHandle { _private: () })
}

pub(crate) fn update_level(level: LevelFilter) -> Result<(), UpdateError> {
    check_update_context()?;
    let manager = CONTROL.lock();
    if let Some(updater) = *manager {
        // The manager takes its policy lock before reacquiring CONTROL.
        drop(manager);
        return updater(level);
    }

    let updates: Vec<_> = descriptors()
        .map(|site| Update::new(site, level.is_enabled(Level::Debug)))
        .collect();
    apply_inner(&updates)?;
    super::logger::commit_max_level(level);
    Ok(())
}

#[doc(hidden)]
#[macro_export]
macro_rules! __dynamic_debug {
    ($level:expr, $($arg:tt)+) => {{
        // Start enabled so early calls can consult the global threshold.
        // After initialization a disabled site skips the entire logging path.
        $crate::define_static_branch! {
            static __BRANCH = true;
        }
        $crate::__dynamic_debug!(@register __SITE, $level, Some(__BRANCH.handle()));
        if !__SITE.is_empty() && __BRANCH.is_enabled_unlikely()
            && ($crate::log::dynamic_debug::is_ready()
                || $crate::log::max_level().is_enabled($crate::log::Level::Debug))
        {
            $crate::__dynamic_debug_emit!($($arg)+);
        }
    }};
    // IPI dispatch must remain outside the runtime patcher's writable slots.
    (@software $($arg:tt)+) => {{
        $crate::__dynamic_debug!(@register __SITE, $crate::log::Level::Debug, None);
        if __SITE.first().is_some_and(|site| site.software_enabled()) {
            $crate::__dynamic_debug_emit!($($arg)+);
        }
    }};
    (@register $site:ident, $level:expr, $branch:expr) => {
        const __REGISTER: bool = matches!($level, $crate::log::Level::Debug)
            && $crate::log::STATIC_MAX_LEVEL.is_enabled($crate::log::Level::Debug);
        fn __marker() {}
        const __FUNC: &str = $crate::log::dynamic_debug::func_name(&__marker);
        // A constant-false branch does not remove an inventory submission.
        // Register an empty slice instead, without allocating a descriptor.
        static $site: [$crate::log::dynamic_debug::Descriptor; __REGISTER as usize] =
            [const { $crate::log::dynamic_debug::Descriptor::new(
                module_path!(), file!(), line!(), __FUNC, $branch,
            ) }; __REGISTER as usize];
        $crate::log::dynamic_debug::inventory::submit! {
            $crate::log::dynamic_debug::Registration::new(&$site)
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __dynamic_debug_emit {
    ($($arg:tt)+) => {
        $crate::log::__write_log_record(&$crate::log::Record::new(
            $crate::log::Level::Debug, __log_prefix!(), format_args!($($arg)+),
            module_path!(), file!(), line!(),
        ))
    };
}

#[cfg(ktest)]
mod test {
    use core::sync::atomic::AtomicUsize;

    use super::*;
    use crate::prelude::*;

    const POLICY: PolicyHandle = PolicyHandle { _private: () };

    fn apply(updates: &[Update]) -> Result<(), UpdateError> {
        POLICY.apply(updates, None)
    }

    static ARGUMENT_EVALUATIONS: AtomicUsize = AtomicUsize::new(0);

    #[inline(never)]
    fn evaluate_arguments() {
        crate::debug!(
            "dynamic debug test {}",
            ARGUMENT_EVALUATIONS.fetch_add(1, Ordering::Relaxed)
        );
        crate::log!(
            Level::Debug,
            "dynamic log test {}",
            ARGUMENT_EVALUATIONS.fetch_add(1, Ordering::Relaxed)
        );
    }

    #[inline(never)]
    fn register_levels() {
        crate::info!("info site");
        crate::error!("error site");
        crate::log!(Level::Info, "generic info site");
        crate::debug!("debug site");
        crate::log!(Level::Debug, "generic debug site");
    }

    #[ktest]
    fn catalog_contains_only_debug_sites() {
        register_levels();
        let sites: Vec<_> = descriptors()
            .filter(|site| site.func().ends_with("::register_levels"))
            .collect();
        assert_eq!(sites.len(), 2);
    }

    #[ktest]
    fn patch_context_keeps_ipi_dispatch_selectable() {
        let site = descriptors()
            .find(|site| site.func().ends_with("::do_inter_processor_call"))
            .unwrap();
        assert!(site.branch.is_none());
        let initial = site.enabled();
        apply(&[Update::new(site, false)]).unwrap();
        assert!(!site.software_enabled());
        apply(&[Update::new(site, true)]).unwrap();
        assert!(site.software_enabled());
        apply(&[Update::new(site, initial)]).unwrap();
    }

    #[ktest]
    fn patch_context_rejects_disabled_preemption() {
        let guard = crate::task::disable_preempt();
        let result = apply(&[]);
        drop(guard);
        assert_eq!(result, Err(UpdateError::InvalidContext));
    }

    #[inline(always)]
    fn inline_site<T>() {
        crate::debug!(
            "dynamic debug {} {}",
            core::any::type_name::<T>(),
            ARGUMENT_EVALUATIONS.fetch_add(1, Ordering::Relaxed)
        );
    }

    #[ktest]
    fn inline_site_shares_one_key_across_instances() {
        let mut sites = descriptors().filter(|site| site.func().ends_with("::inline_site"));
        let site = sites.next().unwrap();
        assert!(sites.next().is_none());
        let initial = site.enabled();
        let before = ARGUMENT_EVALUATIONS.load(Ordering::Relaxed);
        apply(&[Update::new(site, false)]).unwrap();
        inline_site::<u8>();
        inline_site::<u16>();
        assert_eq!(ARGUMENT_EVALUATIONS.load(Ordering::Relaxed), before);
        apply(&[Update::new(site, true)]).unwrap();
        inline_site::<u8>();
        inline_site::<u16>();
        assert_eq!(ARGUMENT_EVALUATIONS.load(Ordering::Relaxed), before + 2);
        apply(&[Update::new(site, initial)]).unwrap();
    }

    #[ktest]
    fn failed_policy_update_preserves_level() {
        static UNREGISTERED: Descriptor = Descriptor::new("test", "test", 1, "test", None);
        let original = crate::log::max_level();
        let level = if original == LevelFilter::Debug {
            LevelFilter::Info
        } else {
            LevelFilter::Debug
        };
        let result = POLICY.apply(&[Update::new(&UNREGISTERED, true)], Some(level));
        assert_eq!(result, Err(UpdateError::InvalidDescriptor));
        assert_eq!(crate::log::max_level(), original);
    }

    #[ktest]
    fn disabled_sites_skip_argument_evaluation() {
        let sites: Vec<_> = descriptors()
            .filter(|site| site.func().ends_with("::evaluate_arguments"))
            .collect();
        assert_eq!(sites.len(), 2);
        let restore: Vec<_> = sites
            .iter()
            .map(|site| Update::new(site, site.enabled()))
            .collect();
        let enable: Vec<_> = sites.iter().map(|site| Update::new(site, true)).collect();
        let disable: Vec<_> = sites.iter().map(|site| Update::new(site, false)).collect();
        let initial = sites[0].enabled();
        assert_eq!(
            apply(&[
                Update::new(sites[0], !initial),
                Update::new(sites[0], initial)
            ]),
            Err(UpdateError::InvalidDescriptor)
        );
        assert_eq!(sites[0].enabled(), initial);
        static UNREGISTERED: Descriptor = Descriptor::new("test", "test", 1, "test", None);
        assert_eq!(
            apply(&[
                Update::new(sites[0], !initial),
                Update::new(&UNREGISTERED, true)
            ]),
            Err(UpdateError::InvalidDescriptor)
        );
        assert_eq!(sites[0].enabled(), initial);
        apply(&disable).unwrap();
        let before = ARGUMENT_EVALUATIONS.load(Ordering::Relaxed);
        evaluate_arguments();
        assert_eq!(ARGUMENT_EVALUATIONS.load(Ordering::Relaxed), before);
        apply(&enable).unwrap();
        evaluate_arguments();
        assert_eq!(ARGUMENT_EVALUATIONS.load(Ordering::Relaxed), before + 2);
        apply(&restore).unwrap();
    }
}
