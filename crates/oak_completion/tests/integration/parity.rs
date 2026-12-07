//! Ark's static completion tests on Oak's completion engine.
//!
//! Each submodule corresponds to one Ark file and preserves its test names.
//! Synthetic packages stand in for Ark's R-session and installed-library
//! fixtures. Comments beside assertions explain differences from Ark.
//!
//! The index uses paths relative to `crates/ark/src/lsp/` and omits the
//! `test_` prefix from Ark test names. "Covered" identifies an Oak test
//! asserting the corresponding behavior.
//!
//! `completions/tests/function_completions.rs` -> `function_completions`
//! - Ported: all 18. Session-backed cases use names from `pkg`, attached
//!   with `library(pkg)`, instead of base R's search path.
//! - Differs: `function_call_with_post_hoc_namespace`,
//!   `post_hoc_namespace_before_sources_are_fetched`: rank first instead of
//!   Ark's `0-` sort prefix.
//! - Differs: `empty_parentheses_no_function` offers names before `()`.
//!
//! `completions/resolve.rs` -> `resolve`
//! - Ported: `resolve_target`, as `CompletionData::resolve_request()`.
//! - Unlike Ark, serialized items omit the package. The candidate's documentation
//!   target identifies it. A package item's request takes its name from the
//!   item's label.
//!
//! `completions/provide.rs` -> `provide`
//! - Ported: `dollar_is_empty_without_session`,
//!   `at_is_empty_without_session`,
//!   `call_argument_reaches_composite_sources_without_session`,
//!   `composite_without_session`, `static_answers_have_no_session_slots`,
//!   `dollar_answers_when_custom_declines`, as contexts and static answers.
//! - Covered: `string_subset_lists_no_files_without_session` by
//!   `sources::test_subset_string_lists_no_file_paths`.
//!
//! `completions/sources/composite.rs` -> `composite`
//! - Ported: `completions_on_anonymous_node_keywords`,
//!   `get_completions_on_empty_document`,
//!   `get_completions_on_empty_line_in_non_empty_document`,
//!   `session_search_path_item_is_replaced_by_document_variable`,
//!   `search_path_function_wins_over_workspace_function`,
//!   `object_without_variable_collision_keeps_own_sort_bin`, the last three
//!   with host candidates.
//! - Differs: `session_search_path_item_is_replaced_by_document_variable`
//!   ranks the variable by its own relevance rather than at the duplicate's
//!   position, and `object_without_variable_collision_keeps_own_sort_bin`
//!   uses the rank as `sort_text`.
//! - Covered by `answer`: `object_kinds_from_different_sources_are_deduped`
//!   and `object_collision_with_variable_is_replaced_by_variable`
//!   (`test_object_kinds_collide_and_relevance_wins`),
//!   `variable_collision_with_variable_keeps_own_sort_text`
//!   (`test_equally_relevant_collision_keeps_the_first`),
//!   `objects_with_different_insert_text_are_kept` (same name),
//!   `keyword_and_snippet_with_same_label_are_kept` and
//!   `module_and_function_with_same_label_are_kept`
//!   (`test_same_label_with_other_kinds_is_kept`).
//! - Covered: `session_fill_replaces_static_slot_items` by
//!   `formals::test_host_replaces_the_formals_before_the_answer`.
//! - Left out: `session_reply_keeps_source_precedence` checks Ark's session
//!   slot precedence. Oak ranks host candidates by their relevance.
//! - Left out: `merge_keeps_source_order` checks Ark's session slot order.
//!   Oak ranks by relevance, covered by `ranking.rs` and
//!   `answer::test_sort_text_is_the_rank`.
//!
//! `completions/sources/composite/call.rs` -> `composite_call`
//! - Ported: `call_request`, `no_call_request_in_value_position`. The call is
//!   recorded in value positions for custom callbacks, so the second test
//!   checks that formals do not apply there.
//! - Covered: `no_call_request_outside_parentheses` by
//!   `call_site::test_outside_parentheses`, `described_arguments_without_session`
//!   by `formals::test_only_formals_at_an_empty_argument`,
//!   `described_arguments_from_package_sources` by
//!   `formals::test_namespaced_callee_from_package_sources`,
//!   `undescribed_callee_has_no_static_arguments` by
//!   `formals::test_undescribed_callee_has_no_formals`.
//!
//! `completions/sources/composite/pipe.rs`: no submodule.
//! - Covered: `find_pipe_root_works_with_native_and_magrittr` by
//!   `general::test_pipe_root`, `no_pipe_root_outside_call` by
//!   `general::test_no_pipe_root_outside_a_call`.
//!
//! `completions/sources/composite/keyword.rs` -> `composite_keyword`
//! - Ported: `presence_bare_keywords`, `presence_keyword_snippets`.
//!
//! `completions/sources/composite/subset.rs` -> `composite_subset`
//! - Ported: `recognize_subset`.
//!
//! `completions/sources/unique/comment.rs` -> `unique_comment`
//! - Ported: `comment`, `roxygen_comment_while_working_on_roxygen2`.
//! - Covered: `roxygen_comment` and `roxygen_completion_item` by
//!   `sources::test_roxygen_tags`.
//!
//! `completions/sources/unique/custom.rs` -> `unique_custom`
//! - Ported: `custom_request`, `no_custom_request_outside_call`, as the call
//!   recorded on the context.
//!
//! `completions/sources/unique/extractor.rs` -> `unique_extractor`
//! - Ported: `dollar_slot`, `dollar_slot_before_the_dollar`.
//! - Covered: `at_slot` by `extract::test_after_extract_operator`.
//!
//! `completions/sources/unique/namespace.rs` -> `unique_namespace`
//! - Ported: `namespace_completions_after_colons`,
//!   `namespace_object_resolves_to_topic`, `lazy_data_object_resolves_to_topic`,
//!   `workspace_package_doesnt_depend_on_sources`,
//!   `library_package_items_take_kinds_from_sources`,
//!   `expression_after_colon_colon_doesnt_result_in_completions`,
//!   `empty_set_of_completions_when_not_at_end_of_colons`, with a synthetic
//!   `utils` in place of R's.
//! - Unlike Ark, topic targets omit the package. The candidate's documentation
//!   target identifies it. `sort_text` is the rank.
//! - Covered: `namespace_completions_need_no_session` by
//!   `sources::test_namespace_exports`, `unknown_package_ends_search_without_items`
//!   by `sources::test_namespace_of_unknown_package`,
//!   `empty_set_of_completions_when_on_package_name` by
//!   `namespace::test_cursor_in_package_name_completes_nothing`.
//!
//! `completions/sources/unique/string.rs` -> `unique_string`
//! - Ported: `not_string`, `console_input_resolves_against_working_directory`,
//!   `untitled_document_resolves_against_first_workspace_root`.
//! - Differs: the last two take the fallback directory from the host.
//! - Covered: `outside_quotes` by `string::test_cursor_outside_closed_string`,
//!   `trigger` by `sources::test_triggered_in_string_answers_nothing` and
//!   `string::test_trigger_inside_string_is_recorded`,
//!   `file_paths_need_no_session` by `sources::test_file_paths`,
//!   `file_paths_in_unclosed_string_at_end_of_file`,
//!   `file_paths_ignore_text_after_cursor` and `file_paths_with_invalid_escape`
//!   by the `sources` tests of the same names.
//! - Left out: `decode_string_agrees_with_r`, which compares `oak_core`'s
//!   decoder with R's parser and needs R.
//!
//! `completions/sources/unique/subset.rs` -> `unique_subset`
//! - Ported: `string_subset_object`.
//!
//! `completions/sources/utils.rs` -> `sources_utils`
//! - Ported: `call_node_position_type`, as the call site's position.
//!
//! `call_arguments.rs`: no submodule.
//! - Covered by `call_site`: `call_arguments_at`
//!   (`test_arguments_before_and_after_cursor`,
//!   `test_namespaced_callee_and_named_argument`),
//!   `call_arguments_outside_parentheses` (`test_outside_parentheses`),
//!   `active_parameter` (`test_active_formal`).
//!
//! `completions/completion_item.rs`, `completions/function_context.rs` and
//! the other source modules have no tests. The tests under
//! `completions/r_completions/` and in `completions/r_completions.rs` are
//! for session evaluation and are outside this suite.

use oak_completion::ContextKind;
use oak_completion::GeneralContext;

use crate::support::context_at;

mod composite;
mod composite_call;
mod composite_keyword;
mod composite_subset;
mod function_completions;
mod provide;
mod resolve;
mod sources_utils;
mod unique_comment;
mod unique_custom;
mod unique_extractor;
mod unique_namespace;
mod unique_string;
mod unique_subset;

fn kind_at(code: &str) -> Option<ContextKind> {
    context_at(code).map(|context| context.kind)
}

fn general_at(code: &str) -> GeneralContext {
    match kind_at(code) {
        Some(ContextKind::General(general)) => general,
        kind => panic!("not a general context at {code:?}: {kind:?}"),
    }
}
