import { listen } from "@tauri-apps/api/event";

import { loadPatchInfos } from "$lib/module";
import type { PatchInfoExt } from "$lib/types";

class LoadedPatchesStore {
  patches = $state.raw<PatchInfoExt[]>([]);
  private refreshSeq = 0;

  /** Listen while Open Patches is visible. Local actions also rely on these events. */
  watch() {
    const listeners = [
      "ma:patch_added",
      "ma:patch_removed",
      "ma:patch_renamed",
      "ma:patch_running_changed",
      "ma:patch_saved",
    ].map((event) => listen(event, () => this.refresh()));
    void this.refresh();
    return () => {
      for (const listener of listeners) void listener.then((unlisten) => unlisten());
    };
  }

  /** Re-read the patches core has loaded. Discards stale responses. */
  async refresh(): Promise<void> {
    const seq = ++this.refreshSeq;
    try {
      const patches = await loadPatchInfos();
      if (this.refreshSeq !== seq) return;
      this.patches = patches;
    } catch (e) {
      console.error("Failed to load patches:", e);
    }
  }
}

export const loadedPatchesStore = new LoadedPatchesStore();
