//! The arguments of a next action, built one way for every action kind:
//! a value the action carries, one of a fixed set, or one the caller
//! supplies. A leaf the verdict and the repair actions share.

use super::types::{ActionArg, ArgValue};

/// A known argument: the action carries it.
pub(super) fn given(name: &str, value: &str) -> ActionArg {
    ActionArg {
        name: name.into(),
        value: ArgValue::Given {
            value: value.into(),
        },
        required: true,
    }
}

/// One of `options`, with the engine's own pick as `default`.
pub(super) fn choice(name: &str, options: &[&str], default: Option<&str>) -> ActionArg {
    ActionArg {
        name: name.into(),
        value: ArgValue::Choice {
            options: options.iter().map(|o| o.to_string()).collect(),
            default: default.map(str::to_string),
        },
        required: true,
    }
}

/// A required argument the caller supplies; `hint` says what.
pub(super) fn supplied(name: &str, hint: &str) -> ActionArg {
    ActionArg {
        name: name.into(),
        value: ArgValue::Supplied { hint: hint.into() },
        required: true,
    }
}

/// [`supplied`], optional.
pub(super) fn optional(name: &str, hint: &str) -> ActionArg {
    ActionArg {
        required: false,
        ..supplied(name, hint)
    }
}
