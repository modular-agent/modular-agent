import type { SettingsSource, SettingsSourceInfo } from "$lib/layered-settings";
import { getSettingsSources } from "$lib/modular_agent";

class SettingsDialogState {
  open = $state(false);

  /** The settings sources in effect, lowest precedence first. */
  sources = $state<SettingsSourceInfo[]>([]);

  /** The source that edits to layered settings (modules, MCP server) are saved to. */
  target = $state<SettingsSource>("user");

  /** The sources that are files. The command line is read, never saved to. */
  get writable(): SettingsSourceInfo[] {
    return this.sources.filter((info) => info.path !== null);
  }

  async loadSources() {
    this.sources = await getSettingsSources();
    // The lowest one, normally the user's: what is saved there applies to
    // every workspace.
    this.target = this.writable[0]?.source ?? "user";
  }
}

export const settingsDialog = new SettingsDialogState();
