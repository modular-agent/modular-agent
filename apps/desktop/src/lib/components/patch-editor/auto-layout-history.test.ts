import { describe, expect, it } from "vitest";

import { canvasPosition, frameSpecToNode, placeNode, withFrameRect } from "$lib/frames";
import { moduleSpecToNode } from "$lib/module";
import type { CanvasNode, PatchNode } from "$lib/types";

import { computeAutoLayout } from "./auto-layout";
import type { EditorState } from "./context.svelte";
import { AutoLayoutCommand, CommandHistory } from "./history.svelte";

function fixture() {
  const f = frameSpecToNode({ id: "f", x: 50, y: 60, width: 480, height: 320 });
  const modules = [
    { id: "a", def_name: "test", frame: "f", x: 500, y: 700, width: 240, height: 240 },
    { id: "b", def_name: "test", frame: "f", x: 100, y: 100, width: 240, height: 240 },
  ];
  let nodes: CanvasNode[] = [f, ...modules.map((n) => moduleSpecToNode(n, [f]))];
  const persisted = new Map(modules.map((n) => [n.id, { ...n }]));
  let persistedFrame = { x: 50, y: 60, width: 480, height: 320 };
  const editor = {
    async setFrameRect(id: string, rect: typeof persistedFrame) {
      nodes = withFrameRect(nodes, id, rect);
      persistedFrame = { ...rect };
    },
    async moveNodeTo(id: string, point: { x: number; y: number }, frame?: string | null) {
      const n = nodes.find((n) => n.id === id) as PatchNode;
      nodes = nodes.map((candidate) =>
        candidate === n ? placeNode(n, point, frame ?? n.data.frame ?? null, nodes) : candidate,
      );
      persisted.set(id, { ...persisted.get(id)!, ...point });
    },
  } as unknown as EditorState;
  const result = computeAutoLayout(
    modules,
    [{ id: "f", ...persistedFrame }],
    [{ source: "a", target: "b" }],
    "all",
    240,
  );
  const command = new AutoLayoutCommand(
    modules.map((n) => ({
      id: n.id,
      oldPosition: { x: n.x, y: n.y },
      newPosition: result.positions.get(n.id)!,
      frame: "f",
    })),
    [{ id: "f", oldRect: { ...persistedFrame }, newRect: result.frames.get("f")! }],
  );
  const snapshot = () => ({
    frame: { ...persistedFrame },
    modules: [...persisted.values()].map((n) => ({ ...n })),
    positions: nodes.filter((n) => n.type !== "frame").map((n) => canvasPosition(n, nodes)),
  });
  return { editor, command, snapshot, result };
}

describe("auto layout history", () => {
  it("restores frame rectangles and absolute persisted module coordinates in one undo/redo", async () => {
    const { editor, command, snapshot, result } = fixture();
    const history = new CommandHistory(100);
    const before = snapshot();
    await history.executeAndPush(editor, command);
    const after = snapshot();
    expect(history.undoStack).toHaveLength(1);
    expect(after.frame).toEqual(result.frames.get("f"));
    expect(after.positions).toEqual([...result.positions.values()]);
    // Reconstruct the canvas as on reload from the persisted specs.
    const loadedFrame = frameSpecToNode({ id: "f", ...after.frame });
    const loaded = [loadedFrame, ...after.modules.map((n) => moduleSpecToNode(n, [loadedFrame]))];
    expect(loaded.slice(1).map((n) => canvasPosition(n, loaded))).toEqual(after.positions);
    expect(await history.undo(editor)).toBe(true);
    expect(snapshot()).toEqual(before);
    expect(await history.redo(editor)).toBe(true);
    expect(snapshot()).toEqual(after);
  });

  it("drops changes to members of a frame deleted externally", () => {
    const { command } = fixture();
    expect(command.pruneExternalRemovals(new Set(["frame:f"]))).toBe(false);
  });

  it("leaves the frame a module is in alone, also after an external change", async () => {
    const frames: unknown[] = [];
    const command = new AutoLayoutCommand(
      [{ id: "m", oldPosition: { x: 0, y: 0 }, newPosition: { x: 240, y: 0 }, frame: "f" }],
      [],
    );
    const editor = {
      // moveNodeTo puts a module into the frame it is given: undefined keeps it.
      async moveNodeTo(_id: string, _point: unknown, frame?: string | null) {
        frames.push(frame);
      },
    } as unknown as EditorState;
    await command.execute(editor);
    await command.undo(editor);
    expect(frames).toEqual([undefined, undefined]);
  });

  it("remaps recreated module ids", async () => {
    const calls: string[] = [];
    const command = new AutoLayoutCommand(
      [{ id: "old", oldPosition: { x: 0, y: 0 }, newPosition: { x: 240, y: 0 } }],
      [],
    );
    command.remapId("old", "new");
    const editor = {
      async moveNodeTo(id: string) {
        calls.push(id);
      },
    } as unknown as EditorState;
    await command.execute(editor);
    await command.undo(editor);
    expect(calls).toEqual(["new", "new"]);
  });

  it("rolls back partial layout on a persistence error", async () => {
    const { editor, command, snapshot } = fixture();
    const before = snapshot();
    const original = editor.moveNodeTo.bind(editor);
    let calls = 0;
    editor.moveNodeTo = async (...args) => {
      if (++calls === 2) throw new Error("write failed");
      await original(...args);
    };
    const history = new CommandHistory(100);
    await expect(history.executeAndPush(editor, command)).rejects.toThrow("write failed");
    expect(snapshot()).toEqual(before);
    expect(history.undoStack).toHaveLength(0);
    expect(history.executing).toBe(false);
  });
});
