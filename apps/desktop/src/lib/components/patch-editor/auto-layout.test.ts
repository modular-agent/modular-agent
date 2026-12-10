import { describe, expect, it } from "vitest";

import {
  computeAutoLayout,
  type LayoutModule,
  type LayoutFrame,
  type LayoutEdge,
} from "./auto-layout";

const node = (id: string, extra: Partial<LayoutModule> = {}): LayoutModule => ({
  id,
  x: 0,
  y: 0,
  width: 240,
  height: 240,
  ...extra,
});
const edge = (source: string, target: string): LayoutEdge => ({ source, target });
const frame = (id: string, extra: Partial<LayoutFrame> = {}): LayoutFrame => ({
  id,
  x: 0,
  y: 0,
  width: 480,
  height: 320,
  ...extra,
});

function expectNoOverlap(nodes: LayoutModule[], positions: Map<string, { x: number; y: number }>) {
  const rects = nodes.map((n) => ({ ...n, ...positions.get(n.id)! }));
  for (let i = 0; i < rects.length; i++)
    for (let j = i + 1; j < rects.length; j++) {
      const a = rects[i],
        b = rects[j];
      expect(
        a.x >= b.x + b.width ||
          b.x >= a.x + a.width ||
          a.y >= b.y + b.height ||
          b.y >= a.y + a.height,
        `${a.id} overlaps ${b.id}`,
      ).toBe(true);
    }
}

describe("auto layout", () => {
  it("avoids collisions between selections in overlapping fixed frames", () => {
    const nodes = [
      node("a", { frame: "f", selected: true }),
      node("b", { frame: "g", selected: true }),
    ];
    const frames = [frame("f"), frame("g")];
    const edges = [edge("a", "b")];
    const result = computeAutoLayout(nodes, frames, edges, "selection", 240);
    expectNoOverlap(nodes, result.positions);
    expect(result).toEqual(
      computeAutoLayout(nodes, [...frames].reverse(), edges, "selection", 240),
    );
    expect(result.frames.get("f")!.x).toBe(0);
    expect(result.frames.get("g")!.x).toBe(0);
  });

  it("retains a free-size follower to the left of its anchor without clamping to the layout origin", () => {
    const nodes = [
      node("a", { x: 1000 }),
      node("b", { x: 0 }),
      node("note", { x: 813, y: 19, width: 70, height: 70, freeSize: true }),
    ];
    const result = computeAutoLayout(nodes, [], [edge("a", "b")], "all", 240);
    expect(result.positions.get("note")).toEqual({ x: result.positions.get("a")!.x - 187, y: 19 });
    expectNoOverlap(nodes, result.positions);
  });

  it("places a diamond left to right with variable sizes and a custom grid", () => {
    const nodes = [node("a", { width: 700 }), node("b"), node("c", { height: 510 }), node("d")];
    const edges = [edge("a", "b"), edge("a", "c"), edge("b", "d"), edge("c", "d")];
    const { positions } = computeAutoLayout(nodes, [], edges, "all", 100);
    for (const e of edges)
      expect(positions.get(e.target)!.x).toBeGreaterThan(positions.get(e.source)!.x);
    for (const p of positions.values()) {
      expect(p.x % 100).toBe(0);
      expect(p.y % 100).toBe(0);
    }
    expectNoOverlap(nodes, positions);
  });

  it("accepts cycles, self loops and duplicate edges deterministically", () => {
    const nodes = [node("a"), node("b"), node("c"), node("d")];
    const edges = [edge("a", "b"), edge("b", "a"), edge("a", "b"), edge("b", "c"), edge("d", "d")];
    const result = computeAutoLayout(nodes, [], edges, "all", 240);
    expect(result).toEqual(
      computeAutoLayout([...nodes].reverse(), [], [...edges].reverse(), "all", 240),
    );
    expect(result.positions.get("a")!.x).toBe(result.positions.get("b")!.x);
    expect(result.positions.get("c")!.x).toBeGreaterThan(result.positions.get("b")!.x);
    expectNoOverlap(nodes, result.positions);
  });

  it("preserves nearby isolated offsets, but does not snap free-size followers", () => {
    const nodes = [
      node("a", { x: 400 }),
      node("b", { x: 0 }),
      node("note", { x: 413, y: 301, width: 90, height: 70, freeSize: true }),
    ];
    const result = computeAutoLayout(nodes, [], [edge("a", "b")], "all", 240);
    const p = result.positions.get("note")!,
      anchor = result.positions.get("a")!;
    expect(p).toEqual({ x: anchor.x + 13, y: anchor.y + 301 });
    expect(p.x % 240).not.toBe(0);
    expectNoOverlap(nodes, result.positions);
  });

  it("corrects overlapping isolated followers and snaps only ordinary nodes", () => {
    const nodes = [
      node("a"),
      node("b"),
      node("c", { x: 13, y: 17 }),
      node("d", { x: 21, y: 22, freeSize: true, width: 90, height: 70 }),
    ];
    const { positions } = computeAutoLayout(nodes, [], [edge("a", "b")], "all", 240);
    expectNoOverlap(nodes, positions);
    expect(positions.get("c")!.x % 240).toBe(0);
    expect(positions.get("c")!.y % 240).toBe(0);
    expect(positions.get("d")!.x % 240).not.toBe(0);
  });

  it("leaves isolated nodes without an anchor and an empty selection unchanged", () => {
    const nodes = [node("a", { x: 37, y: 61 }), node("b", { x: 51, y: 12 })];
    for (const scope of ["all", "selection"] as const) {
      const result = computeAutoLayout(nodes, [], [], scope, 240);
      expect(result.positions.get("a")).toEqual({ x: 37, y: 61 });
      expect(result.positions.get("b")).toEqual({ x: 51, y: 12 });
    }
  });

  it("keeps unselected nodes fixed and avoids them", () => {
    const nodes = [node("a", { selected: true }), node("b", { selected: true }), node("fixed")];
    const { positions } = computeAutoLayout(nodes, [], [edge("a", "b")], "selection", 240);
    expect(positions.get("fixed")).toEqual({ x: 0, y: 0 });
    expectNoOverlap(nodes, positions);
  });

  it("lays out frame contents before arranging frames along external edges", () => {
    const nodes = [
      node("a", { frame: "f" }),
      node("b", { frame: "f" }),
      node("c", { frame: "g" }),
      node("d"),
    ];
    const frames = [frame("f", { x: 17, y: 29 }), frame("g")];
    const result = computeAutoLayout(
      nodes,
      frames,
      [edge("a", "b"), edge("b", "c"), edge("c", "d")],
      "all",
      240,
    );
    for (const n of nodes) {
      const p = result.positions.get(n.id)!;
      expect(p.x % 240).toBe(0);
      expect(p.y % 240).toBe(0);
      if (n.frame) {
        const r = result.frames.get(n.frame)!;
        expect(p.x).toBeGreaterThanOrEqual(r.x + 240);
        expect(p.y).toBeGreaterThanOrEqual(r.y + 240);
        expect(p.x + n.width).toBeLessThanOrEqual(r.x + r.width - 240);
        expect(p.y + n.height).toBeLessThanOrEqual(r.y + r.height - 240);
      }
    }
    expect(result.frames.get("g")!.x).toBeGreaterThan(result.frames.get("f")!.x);
    expectNoOverlap(nodes, result.positions);
  });

  it("expands a partially selected frame without moving its other members", () => {
    const nodes = [
      node("a", { frame: "f", selected: true }),
      node("b", { frame: "f", x: 240, y: 240 }),
      node("c", { frame: "g", x: 1400 }),
    ];
    const frames = [frame("f"), frame("g", { x: 1300 })];
    const result = computeAutoLayout(nodes, frames, [edge("a", "b")], "selection", 240);
    expect(result.positions.get("b")).toEqual({ x: 240, y: 240 });
    expect(result.frames.get("f")).toEqual({ x: 0, y: 0, width: 720, height: 1200 });
    // The frame to the right makes room for the growth, with its module.
    expect(result.frames.get("g")).toEqual({ x: 1540, y: 0, width: 480, height: 320 });
    expect(result.positions.get("c")).toEqual({ x: 1640, y: 0 });
    expectNoOverlap(nodes, result.positions);
  });

  it("moves what is beside a growing frame instead of covering it", () => {
    const nodes = [
      node("a", { frame: "f", x: 240, y: 240, selected: true }),
      node("b", { frame: "f", x: 240, y: 600, selected: true }),
      node("right", { x: 960, y: 480 }),
      node("below", { x: 240, y: 1200 }),
      node("left", { x: -480, y: 480 }),
    ];
    const frames = [frame("f", { width: 960, height: 960 })];
    const result = computeAutoLayout(nodes, frames, [edge("a", "b")], "selection", 240);
    expect(result.positions.get("a")).toEqual({ x: 240, y: 240 });
    expect(result.positions.get("b")).toEqual({ x: 720, y: 240 });
    // Only the width grew, so only what was to the right moves.
    expect(result.frames.get("f")).toEqual({ x: 0, y: 0, width: 1200, height: 960 });
    expect(result.positions.get("right")).toEqual({ x: 1200, y: 480 });
    expect(result.positions.get("below")).toEqual({ x: 240, y: 1200 });
    expect(result.positions.get("left")).toEqual({ x: -480, y: 480 });
    expectNoOverlap(nodes, result.positions);
    // Laying the result out again changes nothing.
    const again = computeAutoLayout(
      nodes.map((n) => ({ ...n, ...result.positions.get(n.id)! })),
      frames.map((f) => ({ ...f, ...result.frames.get(f.id)! })),
      [edge("a", "b")],
      "selection",
      240,
    );
    expect(again).toEqual(result);
  });

  it("moves what is below a frame that grows down, by whole grid steps", () => {
    const nodes = [
      node("a", { frame: "f", x: 240, y: 240, selected: true }),
      node("b", { frame: "f", x: 240, y: 240 }),
      node("below", { x: 0, y: 720 }),
      node("right", { x: 720, y: 0 }),
    ];
    const frames = [frame("f", { width: 720, height: 700 })];
    const result = computeAutoLayout(nodes, frames, [edge("a", "b")], "selection", 240);
    // `a` goes under `b`, which stays: the frame needs 500 more, others move 720.
    expect(result.positions.get("a")).toEqual({ x: 240, y: 720 });
    expect(result.frames.get("f")).toEqual({ x: 0, y: 0, width: 720, height: 1200 });
    expect(result.positions.get("below")).toEqual({ x: 0, y: 1440 });
    expect(result.positions.get("right")).toEqual({ x: 720, y: 0 });
    expectNoOverlap(nodes, result.positions);
  });

  it("leaves a partially selected frame as it is when nothing in it moves", () => {
    const nodes = [
      node("u", { frame: "f", x: 240, y: 240, selected: true }),
      node("v", { frame: "f", x: 600, y: 240 }),
    ];
    const frames = [frame("f", { width: 960, height: 600 })];
    const result = computeAutoLayout(nodes, frames, [], "selection", 240);
    expect(result.positions.get("u")).toEqual({ x: 240, y: 240 });
    expect(result.positions.get("v")).toEqual({ x: 600, y: 240 });
    expect(result.frames.get("f")).toEqual({ x: 0, y: 0, width: 960, height: 600 });
  });

  it("stays where it is when an isolated module is above the connected ones", () => {
    const nodes = [node("a", { y: 240 }), node("b", { x: 480, y: 240 }), node("iso", { x: 240 })];
    const { positions } = computeAutoLayout(nodes, [], [edge("a", "b")], "all", 240);
    expect(positions.get("a")).toEqual({ x: 0, y: 240 });
    expect(positions.get("b")).toEqual({ x: 480, y: 240 });
    expect(positions.get("iso")).toEqual({ x: 240, y: 0 });
  });

  it("keeps the modules of a frame at a fractional position exact", () => {
    const nodes = [
      node("m", { frame: "f", x: 480, y: 480 }),
      node("s1", { x: 2400, y: 2400, selected: true }),
      node("s2", { x: 2400, y: 2880, selected: true }),
    ];
    const frames = [frame("f", { x: 100.3, y: 57.7, width: 960, height: 960 })];
    const result = computeAutoLayout(nodes, frames, [edge("s1", "s2")], "selection", 240);
    expect(result.positions.get("m")).toEqual({ x: 480, y: 480 });
    expect(result.frames.get("f")).toEqual({ x: 100.3, y: 57.7, width: 960, height: 960 });
    // A frame that does move takes its modules along by whole grid steps.
    const all = computeAutoLayout(
      [node("m", { frame: "f", x: 480, y: 480 }), node("n", { x: 0, y: 0 })],
      frames,
      [edge("n", "m")],
      "all",
      240,
    );
    expect(all.frames.get("f")!.x).toBe(100.3 + 480);
    expect(all.positions.get("m")).toEqual({ x: 960, y: 480 });
  });

  it("expands a selected frame to include all its members, and preserves empty frame size", () => {
    const nodes = [node("a", { frame: "f" }), node("b", { frame: "f" })];
    const frames = [frame("f", { selected: true }), frame("empty", { selected: true })];
    const result = computeAutoLayout(nodes, frames, [edge("a", "b")], "selection", 240);
    expect(result.positions.get("b")!.x).toBeGreaterThan(result.positions.get("a")!.x);
    expect(result.frames.get("empty")!.width).toBe(480);
    expect(result.frames.get("empty")!.height).toBe(320);
  });

  it("does not choose an anchor from another frame or follow it when unselected", () => {
    const nodes = [
      node("a", { frame: "f", selected: true }),
      node("b", { frame: "f", selected: true }),
      node("note", { frame: "g", x: 13, y: 17, selected: true }),
      node("fixed", { frame: "f", x: 900, y: 900 }),
    ];
    const result = computeAutoLayout(
      nodes,
      [frame("f"), frame("g")],
      [edge("a", "b")],
      "selection",
      240,
    );
    expect(result.positions.get("note")).toEqual({ x: 13, y: 17 });
    expect(result.positions.get("fixed")).toEqual({ x: 900, y: 900 });
  });

  it("does not confuse a frame and module with the same id or mutate input", () => {
    const nodes = [node("f", { frame: "f" }), node("b")];
    const frames = [frame("f")];
    const before = JSON.stringify({ nodes, frames });
    const result = computeAutoLayout(
      nodes,
      frames,
      [edge("f", "b"), edge("missing", "b")],
      "all",
      240,
    );
    expect(result.positions.size).toBe(2);
    expect(result.frames.size).toBe(1);
    expect(JSON.stringify({ nodes, frames })).toBe(before);
    expectNoOverlap(nodes, result.positions);
  });
});
