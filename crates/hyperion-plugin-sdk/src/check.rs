//! A development check for the parts of a plug-in the compiler cannot verify.

use std::fmt;

use crate::wrapper::BYPASS_KEY;
use crate::{ParamFlags, ParamTable, ParamTableError, Plugin};

/// What [`check_plugin`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginError {
    /// The class id is all zero: the module does not list the class.
    NoClassId,
    /// The controller has the same class id as the processor.
    SameClassIds,
    /// The name is empty.
    NoName,
    /// The parameter list is not valid: hosts cannot create the plug-in.
    Params(ParamTableError),
    /// A parameter has the key the wrapper gives its own bypass switch, but is not marked
    /// [`ParamFlags::BYPASS`]: hosts cannot create the plug-in.
    ReservedKey(&'static str),
    /// The range of the parameter with this key is empty, not finite, or has a curve of 0 or less.
    BadRange(&'static str),
    /// The default of the parameter with this key is outside its range.
    BadDefault(&'static str),
    /// [`Plugin::accepts_layout`] refuses the default layout of [`Plugin::buses`].
    DefaultLayoutRefused,
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoClassId => f.write_str("the class id is all zero"),
            Self::SameClassIds => f.write_str("the controller and the processor share a class id"),
            Self::NoName => f.write_str("the plug-in has no name"),
            Self::Params(e) => write!(f, "{e}"),
            Self::ReservedKey(key) => write!(
                f,
                "parameter {key:?} has the key of the built-in bypass switch, but is no bypass"
            ),
            Self::BadRange(key) => write!(f, "parameter {key:?} has no usable range"),
            Self::BadDefault(key) => {
                write!(f, "the default of parameter {key:?} is outside its range")
            }
            Self::DefaultLayoutRefused => {
                f.write_str("the plug-in does not accept its own default bus layout")
            }
        }
    }
}

impl std::error::Error for PluginError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Params(e) => Some(e),
            _ => None,
        }
    }
}

/// Checks the declarations of a plug-in. A host only says "cannot be created" when one of them is
/// wrong; put this in a test to get the reason:
///
/// ```
/// # use hyperion_plugin_sdk::*;
/// # struct MyPlugin;
/// # impl Plugin for MyPlugin {
/// #     const INFO: PluginInfo = PluginInfo::effect("Mine", class_id(1, 2, 3, 4));
/// #     fn new() -> Self { Self }
/// #     fn params() -> Vec<ParamInfo> { Vec::new() }
/// #     fn prepare(&mut self, _: &Setup, _: &Layout) {}
/// #     fn process(&mut self, _: &mut ProcessContext<'_>) {}
/// # }
/// // #[test]
/// fn the_plugin_is_valid() {
///     assert_eq!(check_plugin::<MyPlugin>(), Ok(()));
/// }
/// # the_plugin_is_valid();
/// ```
///
/// # Errors
/// The first problem found.
pub fn check_plugin<P: Plugin>() -> Result<(), PluginError> {
    let info = P::info();
    if !info.is_available() {
        return Err(PluginError::NoClassId);
    }
    if info.controller_class_id() == info.class_id {
        return Err(PluginError::SameClassIds);
    }
    if info.name.is_empty() {
        return Err(PluginError::NoName);
    }
    let table = ParamTable::new(P::params()).map_err(PluginError::Params)?;
    for p in table.as_slice() {
        if p.key == BYPASS_KEY && !p.flags.contains(ParamFlags::BYPASS) {
            return Err(PluginError::ReservedKey(p.key));
        }
        if !p.has_valid_range() {
            return Err(PluginError::BadRange(p.key));
        }
        if !p.has_valid_default() {
            return Err(PluginError::BadDefault(p.key));
        }
    }
    if !P::accepts_layout(&P::buses().default_layout()) {
        return Err(PluginError::DefaultLayoutRefused);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Layout, ParamInfo, PluginInfo, ProcessContext, Setup, class_id};

    macro_rules! plugin {
        ($name:ident, $info:expr, $params:expr, $layout:expr) => {
            struct $name;
            impl Plugin for $name {
                const INFO: PluginInfo = $info;
                fn new() -> Self {
                    Self
                }
                fn params() -> Vec<ParamInfo> {
                    $params
                }
                fn accepts_layout(_: &Layout) -> bool {
                    $layout
                }
                fn prepare(&mut self, _: &Setup, _: &Layout) {}
                fn process(&mut self, _: &mut ProcessContext<'_>) {}
            }
        };
    }

    const GOOD: PluginInfo = PluginInfo::effect("A", class_id(1, 2, 3, 4));
    const ONE_ID: PluginInfo = GOOD.controller_id(class_id(1, 2, 3, 4));
    const UNNAMED: PluginInfo = PluginInfo::effect("", class_id(1, 2, 3, 4));

    fn toggle(key: &'static str) -> ParamInfo {
        ParamInfo::toggle(key, "T", true)
    }

    fn knob(min: f64, max: f64, default: f64) -> Vec<ParamInfo> {
        vec![ParamInfo::continuous("k", "K", min, max, default)]
    }

    plugin!(Fine, GOOD, vec![toggle("a")], true);
    plugin!(NoId, PluginInfo::RUNTIME, vec![], true);
    plugin!(OneId, ONE_ID, vec![], true);
    plugin!(Unnamed, UNNAMED, vec![], true);
    plugin!(Twice, GOOD, vec![toggle("a"), toggle("a")], true);
    plugin!(Range, GOOD, knob(1.0, 0.0, 0.5), true);
    plugin!(OutsideDefault, GOOD, knob(0.0, 1.0, 2.0), true);
    plugin!(Buses, GOOD, vec![], false);
    plugin!(BypassKey, GOOD, vec![toggle(BYPASS_KEY)], true);
    plugin!(
        OwnBypass,
        GOOD,
        vec![toggle(BYPASS_KEY).flags(ParamFlags::BYPASS)],
        true
    );

    #[test]
    fn each_mistake_has_its_own_answer() {
        assert_eq!(check_plugin::<Fine>(), Ok(()));
        assert_eq!(check_plugin::<NoId>(), Err(PluginError::NoClassId));
        assert_eq!(check_plugin::<OneId>(), Err(PluginError::SameClassIds));
        assert_eq!(check_plugin::<Unnamed>(), Err(PluginError::NoName));
        assert_eq!(
            check_plugin::<Twice>(),
            Err(PluginError::Params(ParamTableError::DuplicateKey("a")))
        );
        assert_eq!(check_plugin::<Range>(), Err(PluginError::BadRange("k")));
        assert_eq!(
            check_plugin::<OutsideDefault>(),
            Err(PluginError::BadDefault("k"))
        );
        assert_eq!(
            check_plugin::<Buses>(),
            Err(PluginError::DefaultLayoutRefused)
        );
        assert_eq!(
            check_plugin::<BypassKey>(),
            Err(PluginError::ReservedKey(BYPASS_KEY))
        );
        assert_eq!(check_plugin::<OwnBypass>(), Ok(()));
    }
}
