//! `define_tool!` — the shared vocabulary for writing a builtin tool.
//!
//! One invocation yields both the async tool fn and a `*_spec()` returning the
//! model-facing [`ToolSpec`], so a tool's schema and implementation are
//! declared together and cannot drift. Every builtin module under
//! [`super::builtins`] uses it; keeping it here (not inside any one tool)
//! is what lets each tool file stay self-contained.
//!
//! [`ToolSpec`]: crate::client::protocol::ToolSpec

// Native adapters can return an internal result with provenance; builtin
// tools otherwise keep the existing ToolOutput return type.
macro_rules! native_result_type {
    () => {
        $crate::tools::tooldefs::ToolOutput
    };
    ($result:ty) => {
        $result
    };
}

macro_rules! define_tool_impl {
    (
        { $($field:ident : $ty:ty),* $(,)? },
        $vis:vis async fn $name:ident($args:ident, $cwd:ident, $policy:ident, $cancel:ident) $(-> $result:ty)?
        $body:block
    ) => {
        $vis async fn $name(
            tool_args: $crate::tools::tooldefs::ToolArgs,
        ) -> anyhow::Result<$crate::tools::macros::native_result_type!($($result)?)>
        {
            #[derive(serde::Deserialize)]
            struct Args {
                $($field: $ty,)*
            }

            let $crate::tools::tooldefs::ToolArgs {
                args: args_value,
                cwd: $cwd,
                policy: $policy,
                cancel: $cancel,
                ..
            } = tool_args;
            let $args: Args = serde_json::from_value(args_value)?;

            (move |$args: Args,
                   $cwd: std::path::PathBuf,
                   $policy: $crate::policy::Policy,
                   $cancel: tokio_util::sync::CancellationToken| async move $body)(
                $args, $cwd, $policy, $cancel,
            )
            .await
        }
    };
}

/// Declare a builtin tool: its description, JSON-schema args, and body.
///
/// Generates `$name` (the async tool fn) and `$spec_fn_name()` (its
/// [`ToolSpec`](crate::client::protocol::ToolSpec)).
macro_rules! define_tool {
    (
        name = $tool_name:literal,
        description = $description:literal,
        args = { $($field:ident : $ty:ty => ( type = $json_ty:literal, description = $field_desc:literal )),* $(,)? },
        required = [$($required:literal),* $(,)?],
        spec_fn = $spec_fn_name:ident,
        $vis:vis async fn $name:ident($args:ident, $cwd:ident, $policy:ident, $cancel:ident) $(-> $result:ty)?
        $body:block
    ) => {
        $crate::tools::macros::define_tool_impl!(
            { $($field: $ty),* },
            $vis async fn $name($args, $cwd, $policy, $cancel) $(-> $result)? $body
        );

        $vis fn $spec_fn_name() -> $crate::client::protocol::ToolSpec {
            serde_json::from_value(serde_json::json!({
                "type": "function",
                "name": $tool_name,
                "description": $description,
                "parameters": {
                    "type": "object",
                    "properties": {
                        $(
                            stringify!($field): {
                                "type": $json_ty,
                                "description": $field_desc,
                            },
                        )*
                    },
                    "required": [$($required),*],
                }
            })).expect("builtin JSON must be parsable")
        }
    };
}

pub(crate) use define_tool;
pub(crate) use define_tool_impl;
pub(crate) use native_result_type;
