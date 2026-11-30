// Settings that come from more than one settings.json: the user's, the
// workspace's, and what the app was started with (`--settings`). Mirrors
// `SettingsSource` and the precedence rule in modular-agent-core's workspace.

export type SettingsSource = "user" | "workspace" | "command_line";

/** Where the value in effect comes from. */
export type SettingsOrigin = SettingsSource | "default";

/** One setting as each source writes it; a source that does not set it is absent. */
export type LayeredValue<T = unknown> = { default: T } & Partial<Record<SettingsSource, T>>;

/** A source in effect. `path` is its settings.json; the command line has none. */
export type SettingsSourceInfo = { source: SettingsSource; path: string | null };

export const SOURCE_LABELS: Record<SettingsOrigin, string> = {
  default: "Default",
  user: "User",
  workspace: "Workspace",
  command_line: "Command line",
};

/** Lowest precedence first. */
const SOURCES: SettingsSource[] = ["user", "workspace", "command_line"];

/** The highest of `sources` that sets the value. */
function highest<T>(value: LayeredValue<T>, sources: SettingsSource[]): SettingsSource | null {
  return [...sources].reverse().find((source) => value[source] !== undefined) ?? null;
}

export function originOf<T>(value: LayeredValue<T>): SettingsOrigin {
  return highest(value, SOURCES) ?? "default";
}

export function effectiveValue<T>(value: LayeredValue<T>): T {
  return value[originOf(value)] as T;
}

/**
 * What the field shows while `target` is being edited: its own value, or the
 * one it inherits from below. A command-line value cannot be edited, so it is
 * shown whatever the target.
 */
export function valueSeenFrom<T>(value: LayeredValue<T>, target: SettingsSource): T {
  if (value.command_line !== undefined) return value.command_line;
  const source = highest(value, SOURCES.slice(0, SOURCES.indexOf(target) + 1));
  return value[source ?? "default"] as T;
}

/** The source above `target` whose value is in effect instead of the target's. */
export function overriddenBy<T>(
  value: LayeredValue<T>,
  target: SettingsSource,
): SettingsSource | null {
  return highest(value, SOURCES.slice(SOURCES.indexOf(target) + 1));
}

/** `value` with `target` set to `next`, or no longer setting it when `next` is null. */
export function withSource<T>(
  value: LayeredValue<T>,
  target: SettingsSource,
  next: T | null,
): LayeredValue<T> {
  const updated = { ...value };
  if (next === null) {
    delete updated[target];
  } else {
    updated[target] = next;
  }
  return updated;
}
