import { listen } from "@tauri-apps/api/event";

import { loadPatchInfos } from "$lib/module";
import type { PatchInfoExt } from "$lib/types";

class LoadedPatchesStore {
  patches = $state.raw<PatchInfoExt[]>([]);
  private refreshSeq = 0;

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

// App-lifetime Tauri event listeners (component-independent, like PatchTreeStore).
// Not origin-filtered: nothing here is changed locally ahead of the backend, so
// our own start, stop, open and close arrive this way too.
$effect.root(() => {
  for (const event of [
    "ma:patch_added",
    "ma:patch_removed",
    "ma:patch_renamed",
    "ma:patch_running_changed",
  ]) {
    listen(event, () => loadedPatchesStore.refresh());
  }
});
