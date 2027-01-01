import { listen } from "@tauri-apps/api/event";

import { expect, it, vi } from "vitest";

import { loadedPatchesStore as store } from "./loaded-patches-store.svelte";
import { loadPatchInfos } from "./module";
import type { PatchInfoExt } from "./types";

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));
vi.mock("./module", () => ({ loadPatchInfos: vi.fn() }));

it("refreshes loaded patches on lifecycle events and ignores stale responses", async () => {
  const unlisten = vi.fn();
  vi.mocked(listen).mockResolvedValue(unlisten);
  const events = vi.mocked(listen).mock.calls;
  const load = vi.mocked(loadPatchInfos);
  let finishInitial!: (patches: PatchInfoExt[]) => void;
  load.mockReturnValueOnce(new Promise((resolve) => (finishInitial = resolve)));
  const stop = store.watch();

  async function change(event: string, patches: PatchInfoExt[]) {
    load.mockResolvedValueOnce(patches);
    const listener = events.find(([name]) => name === event)![1];
    await listener({ event, id: 0, payload: {} });
    expect(store.patches).toEqual(patches);
  }

  const patch = { id: "p", name: "", running: false };
  await change("ma:patch_added", [patch]);
  finishInitial([]);
  await Promise.resolve();
  expect(store.patches).toEqual([patch]);
  const named = { ...patch, name: "Test" };
  await change("ma:patch_renamed", [named]);
  await change("ma:patch_running_changed", [{ ...named, running: true }]);
  await change("ma:patch_saved", [named]);
  await change("ma:patch_removed", []);
  stop();
  await Promise.resolve();
  expect(unlisten).toHaveBeenCalledTimes(events.length);
});
