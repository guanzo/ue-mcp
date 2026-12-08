// @session independent: Constant for this fork's update policy.
/**
 * This build is guanzo/ue-mcp (see FORK.md). npm's ue-mcp is upstream without the native helpers, so the release
 * notices and `ue-mcp update` must not install it over this one. native/sync-upstream.sh merges upstream's stable
 * releases instead.
 */
export const IS_FORK: boolean = true;

export const FORK_UPDATE_MESSAGE =
  "This is the ue-mcp fork (guanzo/ue-mcp). It follows upstream's stable releases through its daily sync, " +
  "not npm; `ue-mcp update <project> --apply-only` still installs this build's bridge into a project.";
