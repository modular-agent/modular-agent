import { invoke } from "@tauri-apps/api/core";

import type { LayeredValue, SettingsSource, SettingsSourceInfo } from "./layered-settings";
import type { CoreSettings } from "./types";

// Tauri

const isEdge = typeof navigator !== "undefined" && navigator.userAgent?.includes("Edg");

// app

export async function exitApp(): Promise<void> {
  await invoke("exit_app_cmd");
}

// settings

export async function getCoreSettings(): Promise<CoreSettings> {
  return await invoke("get_core_settings_cmd");
}

export async function setCoreSettings(newSettings: Partial<CoreSettings>): Promise<void> {
  await invoke("set_core_settings_cmd", { newSettings });
}

/** The settings sources in effect, lowest precedence first. */
export async function getSettingsSources(): Promise<SettingsSourceInfo[]> {
  return await invoke("get_settings_sources_cmd");
}

/** Per module definition and config key: the default and the value each source writes. */
export type GlobalConfigs = Record<string, Record<string, LayeredValue<any>>>;

/** Global configs as written in each settings.json (`${VAR}` references unexpanded). */
export async function getGlobalConfigs(): Promise<GlobalConfigs> {
  return await invoke("get_global_configs_cmd");
}

/** Writes one global config to `source`; `null` removes it from that source. */
export async function setGlobalConfig(
  source: SettingsSource,
  defName: string,
  key: string,
  value: unknown,
): Promise<void> {
  await invoke("set_global_config_cmd", { source, defName, key, value });
}

export type McpServerSettings = {
  enabled: LayeredValue<boolean>;
  port: LayeredValue<number>;
  /** The token in effect. The backend generates it; the frontend only reads it. */
  token: string | null;
};

export async function getMcpServerSettings(): Promise<McpServerSettings> {
  return await invoke("get_mcp_server_settings_cmd");
}

/** Writes `enabled` or `port` to `source` (`null` removes it there) and restarts the server. */
export async function setMcpServerSetting(
  source: SettingsSource,
  key: "enabled" | "port",
  value: boolean | number | null,
): Promise<void> {
  await invoke("set_mcp_server_setting_cmd", { source, key, value });
}

// workspace

export type WorkspaceInfo = {
  dir: string;
  /** The workspace is the home directory. */
  home: boolean;
  home_dir: string | null;
  /** Other workspaces opened before, most recent first. */
  recent: string[];
};

export async function getWorkspace(): Promise<WorkspaceInfo> {
  return await invoke("get_workspace_cmd");
}

/** Closes the app and starts it again on `dir`. Resolves just before the app exits. */
export async function switchWorkspace(dir: string): Promise<void> {
  await invoke("switch_workspace_cmd", { dir });
}

export type AutostartInfo = {
  /** The app starts at login and opens this workspace. */
  enabled: boolean;
  /** The workspace the app opens at login, when it is another one. */
  other_workspace: string | null;
};

export async function getAutostart(): Promise<AutostartInfo> {
  return await invoke("get_autostart_cmd");
}

/** Turns starting at login on for this workspace, or off. */
export async function setAutostart(enabled: boolean): Promise<void> {
  await invoke("set_autostart_cmd", { enabled });
}

export async function getAutoStartPatches(): Promise<string[]> {
  return await invoke("get_auto_start_patches_cmd");
}

export async function setPatchAutoStart(name: string, enabled: boolean): Promise<void> {
  await invoke("set_patch_auto_start_cmd", { name, enabled });
}

/** Generate a fresh MCP server token and restart the server with it. Returns the new token. */
export async function regenerateMcpServerToken(): Promise<string> {
  return await invoke("regenerate_mcp_server_token_cmd");
}

// utilities

export function truncate(str: string, maxLength: number, suffix: string = "..."): string {
  if (str.length <= maxLength) {
    return str;
  }
  return str.slice(0, maxLength) + suffix;
}

export async function getDirEntries(path: string): Promise<string[]> {
  return await invoke("get_dir_entries_cmd", { path });
}

export async function openPatch(name: string): Promise<string> {
  return await invoke("open_patch_cmd", { name });
}

export async function closePatch(id: string): Promise<boolean> {
  return await invoke("close_patch_cmd", { id });
}

export async function movePatch(name: string, targetDir: string): Promise<void> {
  await invoke("move_patch_cmd", { name, targetDir });
}

export async function moveFolder(path: string, targetDir: string): Promise<void> {
  await invoke("move_folder_cmd", { path, targetDir });
}

export async function renamePatch(name: string, newName: string): Promise<void> {
  await invoke("rename_patch_cmd", { name, newName });
}

export async function renameFolder(path: string, newPath: string): Promise<void> {
  await invoke("rename_folder_cmd", { path, newPath });
}

export async function deletePatch(name: string): Promise<string> {
  return await invoke("delete_patch_cmd", { name });
}

export async function deleteFolder(path: string): Promise<void> {
  await invoke("delete_folder_cmd", { path });
}
