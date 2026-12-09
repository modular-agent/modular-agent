import type { FrameSpec, ModuleSpec } from "tauri-plugin-modular-agent-api";
import { describe, expect, it } from "vitest";

import {
  canvasPosition,
  frameAt,
  frameNodeId,
  frameNodeToSpec,
  framesFirst,
  frameSpecToNode,
  isFrameNode,
  placeNode,
  withFrameRect,
  withoutFrame,
} from "./frames";
import { moduleSpecToNode } from "./module";
import type { CanvasNode } from "./types";

function frame(id: string, extra: Record<string, any> = {}): FrameSpec {
  return { id, x: 100, y: 200, width: 400, height: 300, ...extra };
}

function module(id: string, extra: Record<string, any> = {}): ModuleSpec {
  return { id, def_name: "test_module", x: 0, y: 0, width: 120, height: 120, ...extra };
}

/** The nodes of a patch with the frames `f` (and `g`), as patchToFlow lists them. */
function canvas(frames: FrameSpec[], modules: ModuleSpec[]): CanvasNode[] {
  const frameNodes = frames.map(frameSpecToNode);
  return [...frameNodes, ...modules.map((m) => moduleSpecToNode(m, frameNodes))];
}

function byId(nodes: CanvasNode[], id: string): CanvasNode {
  const node = nodes.find((n) => n.id === id);
  if (!node) throw new Error(`no node ${id}`);
  return node;
}

describe("frame nodes", () => {
  it("round-trips a frame's spec, taking the rectangle from the node", () => {
    const node = frameSpecToNode(frame("f", { key: "thread", title: "Chat" }));
    expect(node.id).toBe(frameNodeId("f"));
    expect(isFrameNode(node)).toBe(true);

    const moved = { ...node, position: { x: 10, y: 20 }, width: 500, height: 250 };
    expect(frameNodeToSpec(moved)).toEqual({
      id: "f",
      key: "thread",
      title: "Chat",
      x: 10,
      y: 20,
      width: 500,
      height: 250,
    });
  });

  it("keeps a frame apart from a module of the same id", () => {
    const nodes = canvas([frame("1")], [module("1")]);
    expect(new Set(nodes.map((n) => n.id)).size).toBe(2);
  });
});

describe("module positions", () => {
  it("places a module in a frame relative to it and reads the canvas position back", () => {
    const nodes = canvas([frame("f")], [module("a", { x: 150, y: 260, frame: "f" })]);
    const a = byId(nodes, "a");

    expect(a.parentId).toBe(frameNodeId("f"));
    expect(a.position).toEqual({ x: 50, y: 60 });
    expect(canvasPosition(a, nodes)).toEqual({ x: 150, y: 260 });
  });

  it("leaves a module outside the frames where its spec says", () => {
    const nodes = canvas([frame("f")], [module("a", { x: 150, y: 260 })]);
    const a = byId(nodes, "a");

    expect(a.parentId).toBeUndefined();
    expect(a.position).toEqual({ x: 150, y: 260 });
    expect(canvasPosition(a, nodes)).toEqual({ x: 150, y: 260 });
  });

  it("places a module whose frame is not on the canvas as one outside", () => {
    const a = moduleSpecToNode(module("a", { x: 5, y: 6, frame: "gone" }), []);
    expect(a.parentId).toBeUndefined();
    expect(a.position).toEqual({ x: 5, y: 6 });
  });
});

describe("placeNode", () => {
  it("moves a module into a frame without moving it on the canvas", () => {
    const nodes = canvas([frame("f")], [module("a", { x: 150, y: 260 })]);
    const a = byId(nodes, "a");
    if (isFrameNode(a)) throw new Error("not a module");

    const placed = placeNode(a, { x: 150, y: 260 }, "f", nodes);

    expect(placed.parentId).toBe(frameNodeId("f"));
    expect(placed.data.frame).toBe("f");
    expect(canvasPosition(placed, nodes)).toEqual({ x: 150, y: 260 });
  });

  it("moves a module out of its frame and drops the frame from its data", () => {
    const nodes = canvas([frame("f")], [module("a", { x: 150, y: 260, frame: "f" })]);
    const a = byId(nodes, "a");
    if (isFrameNode(a)) throw new Error("not a module");

    const placed = placeNode(a, { x: 900, y: 900 }, null, nodes);

    expect(placed.parentId).toBeUndefined();
    expect("parentId" in placed).toBe(false);
    expect("frame" in placed.data).toBe(false);
    expect(placed.position).toEqual({ x: 900, y: 900 });
  });
});

describe("frameAt", () => {
  it("finds the frame a point is in, and none outside", () => {
    const nodes = canvas([frame("f")], []);
    expect(frameAt(nodes, { x: 100, y: 200 })).toBe("f");
    expect(frameAt(nodes, { x: 500, y: 500 })).toBe("f");
    expect(frameAt(nodes, { x: 501, y: 300 })).toBeNull();
    expect(frameAt(nodes, { x: 99, y: 300 })).toBeNull();
  });

  it("takes the frame listed last where two overlap", () => {
    const nodes = canvas([frame("f"), frame("g", { x: 300, y: 300 })], []);
    expect(frameAt(nodes, { x: 350, y: 350 })).toBe("g");
    expect(frameAt(nodes, { x: 150, y: 250 })).toBe("f");
  });
});

describe("framesFirst", () => {
  it("returns the same array when the frames are already ahead", () => {
    const nodes = canvas([frame("f")], [module("a")]);
    expect(framesFirst(nodes)).toBe(nodes);
  });

  it("moves frames ahead of the modules, keeping each group's order", () => {
    const [f, a, b] = canvas([frame("f")], [module("a"), module("b")]);
    const g = frameSpecToNode(frame("g"));
    expect(framesFirst([a, f, b, g]).map((n) => n.id)).toEqual([
      frameNodeId("f"),
      frameNodeId("g"),
      "a",
      "b",
    ]);
  });
});

describe("withoutFrame", () => {
  it("removes the frame and leaves its modules where they are", () => {
    const nodes = canvas(
      [frame("f")],
      [module("a", { x: 150, y: 260, frame: "f" }), module("b", { x: 700, y: 0 })],
    );

    const result = withoutFrame(nodes, "f");

    expect(result.map((n) => n.id)).toEqual(["a", "b"]);
    const a = byId(result, "a");
    expect(a.parentId).toBeUndefined();
    expect(a.data.frame).toBeUndefined();
    expect(a.position).toEqual({ x: 150, y: 260 });
    expect(byId(result, "b")).toBe(byId(nodes, "b"));
  });
});

describe("withFrameRect", () => {
  it("resizes from the top left without moving the modules on the canvas", () => {
    const nodes = canvas(
      [frame("f")],
      [module("a", { x: 150, y: 260, frame: "f" }), module("b", { x: 700, y: 0 })],
    );

    const result = withFrameRect(nodes, "f", { x: 60, y: 180, width: 440, height: 320 });

    const f = byId(result, frameNodeId("f"));
    expect(f.position).toEqual({ x: 60, y: 180 });
    expect(f.width).toBe(440);
    expect(f.height).toBe(320);
    expect(canvasPosition(byId(result, "a"), result)).toEqual({ x: 150, y: 260 });
    expect(byId(result, "b")).toBe(byId(nodes, "b"));
  });

  it("keeps the modules' nodes when only the size changes", () => {
    const nodes = canvas([frame("f")], [module("a", { x: 150, y: 260, frame: "f" })]);
    const result = withFrameRect(nodes, "f", { x: 100, y: 200, width: 600, height: 300 });
    expect(byId(result, "a")).toBe(byId(nodes, "a"));
  });
});
