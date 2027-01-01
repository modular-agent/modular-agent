import { afterEach, expect, it, vi } from "vitest";

import { getOrCreateHistory, MoveNodesCommand } from "./components/patch-editor/history.svelte";
import { sharedPatchEvents } from "./shared.svelte";
import { tabStore } from "./tab-store.svelte";

vi.mock("svelte-sonner", () => ({ toast: {} }));
vi.mock("$app/navigation", () => ({ goto: vi.fn() }));

const patch = { origin: "mcp", patch_id: "p", name: "Test" };

function move(id: string) {
  return new MoveNodesCommand([{ id, oldPosition: { x: 0, y: 0 }, newPosition: { x: 5, y: 5 } }]);
}

afterEach(() => tabStore.closeTab("p"));

it("marks a cached history clean on external save before a delayed merge", () => {
  tabStore.openTab("p", "Test");
  const history = getOrCreateHistory("p", 10);
  history.push(move("removed"));
  tabStore.setDirty("p", true);
  sharedPatchEvents.onStructureChanged(patch);
  sharedPatchEvents.onSaved({ ...patch, origin: "desktop" });
  expect(history.dirty).toBe(true);
  sharedPatchEvents.onSaved(patch);
  expect(tabStore.dirtyMap.p).toBe(false);
  expect(getOrCreateHistory("p", 10).dirty).toBe(false);
  history.reconcileExternalChange(
    new Set(["removed"]),
    new Set(),
    sharedPatchEvents.isStructureSaved("p"),
  );
  expect(history.canUndo).toBe(false);
  expect(history.dirty).toBe(false);

  sharedPatchEvents.onStructureChanged(patch);
  history.reconcileExternalChange(new Set(), new Set(), sharedPatchEvents.isStructureSaved("p"));
  expect(history.dirty).toBe(true);
});

it("keeps edits after an external save dirty while pruning saved commands", () => {
  tabStore.openTab("p", "Test");
  const history = getOrCreateHistory("p", 10);
  history.push(move("removed"));
  sharedPatchEvents.onStructureChanged(patch);
  sharedPatchEvents.onSaved(patch);
  history.push(move("local"));
  history.reconcileExternalChange(
    new Set(["removed"]),
    new Set(),
    sharedPatchEvents.isStructureSaved("p"),
  );
  expect(history.dirty).toBe(true);
  expect(history.savedIndex).toBe(0);
});
