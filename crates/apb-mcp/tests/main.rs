//! Single integration-test binary for apb-mcp. Cargo treats every file
//! directly under `tests/` as its own test binary; each fresh binary costs a
//! macOS security-scan on first spawn. Consolidating the 14 former
//! `tests/*.rs` files into modules under `tests/suite/` and driving them from
//! this one `main.rs` collapses that to a single binary. No content was
//! changed in the moved files - only their location and this file are new,
//! except: `include_str!` relative paths adjusted for the extra directory
//! depth, `profile_e2e_test.rs`'s former `#![cfg(unix)]` inner attribute
//! converted to the outer `#[cfg(unix)]` below on its `mod` line, and every
//! former private per-file `static ENV_LOCK` replaced with calls into the
//! single shared lock in `suite/common.rs` (see that file for why: running
//! as modules of one process means separate per-file locks no longer
//! prevent races between files).

// Config isolation: before any test thread starts, the real config dir is
// recorded as forbidden and `XDG_CONFIG_HOME` points at a sandbox that every
// spawned process inherits (`apb_core::config::test_isolation`).
apb_core::isolate_test_config!(env!("CARGO_TARGET_TMPDIR"));

// Billed use (`apb_core::billing`): the stand-in agents these tests start
// have an unknown cost basis, which the default `ask` would hold. Set for
// the whole process before any test thread starts (and inherited by every
// `apb` it spawns); the billing tests clear it or write their own settings.
#[used]
#[cfg_attr(
    any(target_os = "linux", target_os = "android", target_os = "freebsd"),
    unsafe(link_section = ".init_array")
)]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
static BILLING_DEFAULT: extern "C" fn() = billing_default;

extern "C" fn billing_default() {
    // SAFETY: runs before `main`, so no other thread exists yet.
    unsafe { std::env::set_var("APB_TEST_BILLING_DEFAULT", "allow") };
}

#[path = "suite/common.rs"]
mod common;
#[path = "../../apb-engine/tests/support/driver_reaper.rs"]
mod driver_reaper;

#[path = "suite/advisory_tools_test.rs"]
mod advisory_tools_test;
#[path = "suite/ask_server_test.rs"]
mod ask_server_test;
#[cfg(unix)]
#[path = "suite/budget_tools_test.rs"]
mod budget_tools_test;
#[path = "suite/bundled_test.rs"]
mod bundled_test;
#[path = "suite/capture_tools_test.rs"]
mod capture_tools_test;
#[path = "suite/catalog_rank_test.rs"]
mod catalog_rank_test;
#[path = "suite/catalog_tools_test.rs"]
mod catalog_tools_test;
#[path = "suite/connector_policy.rs"]
mod connector_policy;
#[path = "suite/decision_ask_test.rs"]
mod decision_ask_test;
#[path = "suite/discover_tool_test.rs"]
mod discover_tool_test;
#[path = "suite/evidence_tool_test.rs"]
mod evidence_tool_test;
#[path = "suite/forward_patch_tool_test.rs"]
mod forward_patch_tool_test;
#[path = "suite/grade_tool_test.rs"]
mod grade_tool_test;
#[path = "suite/memory_tools_test.rs"]
mod memory_tools_test;
#[path = "suite/next_actions_tools_test.rs"]
mod next_actions_tools_test;
#[path = "suite/patch_tool_test.rs"]
mod patch_tool_test;
#[path = "suite/policy_test.rs"]
mod policy_test;
#[path = "suite/problems_tool_test.rs"]
mod problems_tool_test;
#[cfg(unix)]
#[path = "suite/profile_e2e_test.rs"]
mod profile_e2e_test;
#[path = "suite/profile_privacy_test.rs"]
mod profile_privacy_test;
#[path = "suite/profile_tools_test.rs"]
mod profile_tools_test;
#[path = "suite/promote_tools_test.rs"]
mod promote_tools_test;
#[path = "suite/read_tools_test.rs"]
mod read_tools_test;
#[path = "suite/retro_tool_test.rs"]
mod retro_tool_test;
#[path = "suite/review_tool_test.rs"]
mod review_tool_test;
#[path = "suite/run_answer_test.rs"]
mod run_answer_test;
#[path = "suite/run_lists_test.rs"]
mod run_lists_test;
#[path = "suite/run_tools_test.rs"]
mod run_tools_test;
#[path = "suite/skill_choice_test.rs"]
mod skill_choice_test;
#[path = "suite/stats_tool_test.rs"]
mod stats_tool_test;
#[path = "suite/subplaybook_policy_test.rs"]
mod subplaybook_policy_test;
#[path = "suite/supervisor_tools_test.rs"]
mod supervisor_tools_test;
#[path = "suite/templates_tool_test.rs"]
mod templates_tool_test;
#[path = "suite/trial_tools_test.rs"]
mod trial_tools_test;
#[path = "suite/trigger_tools_test.rs"]
mod trigger_tools_test;
#[path = "suite/write_tools_test.rs"]
mod write_tools_test;
