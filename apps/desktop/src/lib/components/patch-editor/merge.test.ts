import type {
  FrameSpec,
  ModuleSpec,
  ConnectionSpec,
  PatchInfo,
  PatchSpec,
} from "tauri-plugin-modular-agent-api";
import { describe, expect, it } from "vitest";

import { canvasPosition, frameNodeId } from "$lib/frames";
import { patchToFlow } from "$lib/module";
import type { PatchFlow } from "$lib/types";

import { connKey, reconcileFlow } from "./merge";

function module(id: string, extra: Record<string, any> = {}): ModuleSpec {
  return {
    id,
    def_name: "test_module",
    inputs: ["in"],
    outputs: ["out"],
    configs: {},
    x: 0,
    y: 0,
    ...extra,
  };
}

function conn(source: string, target: string, extra: Partial<ConnectionSpec> = {}): ConnectionSpec {
  return { source, source_handle: "out", target, target_handle: "in", ...extra };
}

function flow(
  modules: ModuleSpec[],
  connections: ConnectionSpec[] = [],
  frames: FrameSpec[] = [],
): PatchFlow {
  const info: PatchInfo = { id: "patch-1", name: "Test", running: false };
  const spec: PatchSpec = { modules, connections, frames, viewport: null };
  return patchToFlow(info, spec);
}

function frame(id: string, extra: Record<string, any> = {}): FrameSpec {
  return { id, x: 100, y: 200, width: 400, height: 300, ...extra };
}

describe("connKey", () => {
  it("distinguishes connections by every tuple element", () => {
    const base = connKey("a", "out", "b", "in");
    expect(connKey("a", "out", "b", "in")).toBe(base);
    expect(connKey("a", "out2", "b", "in")).not.toBe(base);
    expect(connKey("a", "out", "b", "config:in")).not.toBe(base);
    expect(connKey("a2", "out", "b", "in")).not.toBe(base);
    expect(connKey("a", "out", "b2", "in")).not.toBe(base);
  });

  it("treats null and undefined handles alike", () => {
    expect(connKey("a", null, "b", undefined)).toBe(connKey("a", undefined, "b", null));
  });
});

describe("reconcileFlow", () => {
  it("returns identical arrays and objects when nothing changed", () => {
    const cur = flow([module("a"), module("b")], [conn("a", "b")]);
    const target = flow([module("a"), module("b")], [conn("a", "b")]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(false);
    expect(result.nodes).toBe(cur.nodes);
    expect(result.edges).toBe(cur.edges);
    expect(result.nodes[0]).toBe(cur.nodes[0]);
    expect(result.edges[0]).toBe(cur.edges[0]);
    expect(result.removedModuleIds.size).toBe(0);
    expect(result.removedConnKeys.size).toBe(0);
  });

  it("appends added nodes and edges at the end", () => {
    const cur = flow([module("a")]);
    const target = flow([module("b"), module("a")], [conn("a", "b")]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(true);
    expect(result.nodes.map((n) => n.id)).toEqual(["a", "b"]);
    expect(result.nodes[0]).toBe(cur.nodes[0]);
    expect(result.edges).toHaveLength(1);
    expect(result.edges[0].source).toBe("a");
    expect(result.removedModuleIds.size).toBe(0);
    expect(result.removedConnKeys.size).toBe(0);
  });

  it("removes nodes and edges and reports removed sets", () => {
    const cur = flow([module("a"), module("b")], [conn("a", "b")]);
    const target = flow([module("a")]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(true);
    expect(result.nodes.map((n) => n.id)).toEqual(["a"]);
    expect(result.nodes[0]).toBe(cur.nodes[0]);
    expect(result.edges).toHaveLength(0);
    expect(result.removedModuleIds).toEqual(new Set(["b"]));
    expect(result.removedConnKeys).toEqual(new Set([connKey("a", "out", "b", "in")]));
  });

  it("applies a geometry-only change with a new node object", () => {
    const cur = flow([module("a")]);
    const target = flow([module("a", { x: 100, y: 50, width: 3, height: 2 })]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(true);
    expect(result.nodes[0]).not.toBe(cur.nodes[0]);
    expect(result.nodes[0].position).toEqual({ x: 100, y: 50 });
    expect(result.nodes[0].width).toBe(3);
    expect(result.nodes[0].height).toBe(2);
  });

  it("applies a data-only change and keeps position", () => {
    const cur = flow([module("a")]);
    const target = flow([module("a", { configs: { key: "value" }, title: "Renamed" })]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(true);
    expect(result.nodes[0]).not.toBe(cur.nodes[0]);
    expect(result.nodes[0].data.configs).toEqual({ key: "value" });
    expect(result.nodes[0].data.title).toBe("Renamed");
    expect(result.nodes[0].position).toEqual({ x: 0, y: 0 });
  });

  it("keeps identity when only the data copy of position is stale", () => {
    // A local move updates node.position (and the backend) but not the
    // x/y mirrored inside data — that difference must not count as a change.
    const cur = flow([module("a")]);
    cur.nodes[0] = { ...cur.nodes[0], position: { x: 100, y: 50 } };
    const target = flow([module("a", { x: 100, y: 50 })]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(false);
    expect(result.nodes[0]).toBe(cur.nodes[0]);
  });

  it("keeps identity when only the data copy of width/height is stale", () => {
    const cur = flow([module("a", { width: 2, height: 1 })]);
    cur.nodes[0] = { ...cur.nodes[0], width: 3, height: 2 };
    const target = flow([module("a", { width: 3, height: 2 })]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(false);
    expect(result.nodes[0]).toBe(cur.nodes[0]);
  });

  it("still applies non-geometry data changes when the data geometry is stale", () => {
    const cur = flow([module("a")]);
    cur.nodes[0] = { ...cur.nodes[0], position: { x: 100, y: 0 } };
    const target = flow([module("a", { x: 100, configs: { key: "v" } })]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(true);
    expect(result.nodes[0].data.configs).toEqual({ key: "v" });
    // The data replacement also refreshes the mirrored geometry
    expect(result.nodes[0].data.x).toBe(100);
  });

  it("preserves selected on changed nodes and edges", () => {
    const cur = flow([module("a"), module("b")], [conn("a", "b")]);
    cur.nodes[0].selected = true;
    cur.edges[0].selected = true;
    const target = flow(
      [module("a", { x: 10, port_colors: { out: 3 } }), module("b")],
      [conn("a", "b")],
    );

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(true);
    expect(result.nodes[0].selected).toBe(true);
    expect(result.edges[0].selected).toBe(true);
  });

  it("propagates port_colors to the surviving edge style, keeping its id", () => {
    const cur = flow([module("a"), module("b")], [conn("a", "b")]);
    const target = flow([module("a", { port_colors: { out: 3 } }), module("b")], [conn("a", "b")]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(true);
    expect(result.edges[0]).not.toBe(cur.edges[0]);
    expect(result.edges[0].id).toBe(cur.edges[0].id);
    expect(result.edges[0].style).toContain("var(--color-module-3)");
  });

  it("identifies edges by their full tuple, not endpoints alone", () => {
    const cur = flow([module("a"), module("b", { configs: { key: 1 } })], [conn("a", "b")]);
    const target = flow(
      [module("a"), module("b", { configs: { key: 1 } })],
      [conn("a", "b", { target_handle: "config:key" })],
    );

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(true);
    expect(result.edges).toHaveLength(1);
    expect(result.edges[0].targetHandle).toBe("config:key");
    expect(result.edges[0].id).not.toBe(cur.edges[0].id);
    expect(result.removedConnKeys).toEqual(new Set([connKey("a", "out", "b", "in")]));
  });

  it("keeps surviving node order and appends additions after it", () => {
    const cur = flow([module("a"), module("b")]);
    const target = flow([module("b"), module("x"), module("a")]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.nodes.map((n) => n.id)).toEqual(["a", "b", "x"]);
  });
});

describe("patchToFlow show_err", () => {
  it("turns on show_err for the source of an err connection", () => {
    const result = flow(
      [module("a"), module("b"), module("c")],
      [conn("a", "b", { source_handle: "err" }), conn("b", "c")],
    );

    const showErr = Object.fromEntries(result.nodes.map((n) => [n.id, n.data.show_err]));
    expect(showErr).toEqual({ a: true, b: undefined, c: undefined });
  });

  it("lets a merge that adds an err connection show the source's handle", () => {
    const cur = flow([module("a"), module("b")]);
    const target = flow([module("a"), module("b")], [conn("a", "b", { source_handle: "err" })]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.nodes.find((n) => n.id === "a")?.data.show_err).toBe(true);
  });
});

describe("reconcileFlow with frames", () => {
  it("returns identical arrays and objects when nothing changed", () => {
    const cur = flow([module("a", { frame: "f" })], [], [frame("f")]);
    const target = flow([module("a", { frame: "f" })], [], [frame("f")]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(false);
    expect(result.nodes).toBe(cur.nodes);
  });

  it("puts an added frame ahead of the modules, the one that went into it included", () => {
    const cur = flow([module("a"), module("b")]);
    const target = flow(
      [module("a", { x: 150, y: 260, frame: "f" }), module("b")],
      [],
      [frame("f")],
    );

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(true);
    expect(result.nodes.map((n) => n.id)).toEqual([frameNodeId("f"), "a", "b"]);
    expect(result.nodes[1].parentId).toBe(frameNodeId("f"));
    expect(result.nodes[1].data.frame).toBe("f");
    expect(canvasPosition(result.nodes[1], result.nodes)).toEqual({ x: 150, y: 260 });
    expect(result.nodes[2]).toBe(cur.nodes[1]);
  });

  it("takes a module out of its frame", () => {
    const cur = flow([module("a", { x: 150, y: 260, frame: "f" })], [], [frame("f")]);
    const target = flow([module("a", { x: 150, y: 260 })], [], [frame("f")]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(true);
    expect(result.nodes[0]).toBe(cur.nodes[0]);
    expect(result.nodes[1].parentId).toBeUndefined();
    expect(result.nodes[1].position).toEqual({ x: 150, y: 260 });
  });

  it("reports a removed frame under its node id and frees its modules", () => {
    const cur = flow([module("a", { x: 150, y: 260, frame: "f" })], [], [frame("f")]);
    const target = flow([module("a", { x: 150, y: 260 })]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.nodes.map((n) => n.id)).toEqual(["a"]);
    expect(result.nodes[0].parentId).toBeUndefined();
    expect(result.removedModuleIds).toEqual(new Set([frameNodeId("f")]));
  });

  it("moves a frame and keeps the nodes of the modules in it", () => {
    const cur = flow([module("a", { x: 150, y: 260, frame: "f" })], [], [frame("f")]);
    // The frame moved by (10, 20), and its module with it.
    const target = flow(
      [module("a", { x: 160, y: 280, frame: "f" })],
      [],
      [frame("f", { x: 110, y: 220 })],
    );

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(true);
    expect(result.nodes[0].position).toEqual({ x: 110, y: 220 });
    // Unchanged relative to the frame, apart from the stale copy in its data.
    expect(result.nodes[1]).toBe(cur.nodes[1]);
  });

  it("applies a frame's key and title", () => {
    const cur = flow([], [], [frame("f")]);
    const target = flow([], [], [frame("f", { key: "thread", title: "Chat" })]);

    const result = reconcileFlow(cur.nodes, cur.edges, target);

    expect(result.changed).toBe(true);
    expect(result.nodes[0].data.key).toBe("thread");
    expect(result.nodes[0].data.title).toBe("Chat");
  });
});
