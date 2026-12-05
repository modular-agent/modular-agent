import type { InstanceInfo, ModuleDefinition } from "tauri-plugin-modular-agent-api";
import { describe, expect, it } from "vitest";

import type { PatchNode } from "$lib/types";

import {
  findInstance,
  instanceKey,
  invalidConnKeys,
  keepShown,
  marksShared,
  restoreNodes,
  withoutSelection,
} from "./instances";
import { connKey } from "./merge";

function node(id: string, configs: Record<string, any> = {}, selected = false): PatchNode {
  return {
    id,
    position: { x: 0, y: 0 },
    selected,
    data: { id, def_name: "test_module", configs },
  };
}

const def = (extra: Partial<ModuleDefinition> = {}): ModuleDefinition => ({
  kind: "test",
  name: "test_module",
  ...extra,
});

describe("findInstance", () => {
  const instances: InstanceInfo[] = [
    { id: { lifetime: "persistent", value: "a" }, stale: false, modules: {} },
    { id: { lifetime: "scoped", value: "a" }, stale: true, modules: {} },
  ];

  it("tells a persistent instance from a scoped one with the same value", () => {
    expect(findInstance(instances, { lifetime: "scoped", value: "a" })?.stale).toBe(true);
    expect(instanceKey(instances[0].id)).not.toBe(instanceKey(instances[1].id));
  });

  it("finds nothing for the primary instance or a released one", () => {
    expect(findInstance(instances, null)).toBeUndefined();
    expect(findInstance(instances, { lifetime: "persistent", value: "b" })).toBeUndefined();
  });
});

describe("invalidConnKeys", () => {
  it("keys the connections the way edges are keyed", () => {
    const keys = invalidConnKeys({
      per_instance: ["b"],
      invalid_connections: [
        { source: "a", source_handle: "out", target: "b", target_handle: "in" },
      ],
    });
    expect(keys.has(connKey("a", "out", "b", "in"))).toBe(true);
    expect(keys.has(connKey("a", "out", "b", "config:x"))).toBe(false);
  });
});

describe("marksShared", () => {
  it("marks nothing in a patch without per-instance modules", () => {
    expect(marksShared("a", def(), new Set())).toBe(false);
  });

  it("marks the shared modules next to per-instance ones", () => {
    const perInstance = new Set(["b"]);
    expect(marksShared("a", def(), perInstance)).toBe(true);
    expect(marksShared("b", def(), perInstance)).toBe(false);
    expect(marksShared("a", null, perInstance)).toBe(true);
  });

  it("leaves out the modules with a port on the instance side", () => {
    const perInstance = new Set(["b"]);
    expect(
      marksShared("enter", def({ shared: true, instance_outputs: ["value"] }), perInstance),
    ).toBe(false);
    expect(
      marksShared("exit", def({ shared: true, instance_inputs: ["value"] }), perInstance),
    ).toBe(false);
    expect(marksShared("ext", def({ shared: true }), perInstance)).toBe(true);
  });
});

describe("withoutSelection", () => {
  it("keeps the objects that were not selected", () => {
    const nodes = [node("a"), node("b", {}, true)];
    const result = withoutSelection(nodes);
    expect(result[0]).toBe(nodes[0]);
    expect(result[1].selected).toBe(false);
    expect(nodes[1].selected).toBe(true);
  });
});

describe("keepShown", () => {
  const id = (n: PatchNode) => n.id;

  it("keeps the nodes on the canvas and takes the rest from the target", () => {
    const shown = [node("shared", { text: "displayed" }), node("primary")];
    const target = [node("shared"), node("copy")];
    const result = keepShown(shown, target, id);

    expect(result[0]).toBe(shown[0]);
    expect(result[1]).toBe(target[1]);
    expect(result).toHaveLength(2);
  });

  it("returns the same array when nothing changed", () => {
    const shown = [node("a"), node("b")];
    expect(keepShown(shown, [node("a"), node("b")], id)).toBe(shown);
  });
});

describe("restoreNodes", () => {
  it("takes the data of the nodes that stayed on the canvas", () => {
    const saved = [node("shared", { text: "old" }, true), node("per-instance", { n: 1 })];
    const shown = [node("shared", { text: "new" }), node("copy", { n: 2 })];
    const result = restoreNodes(saved, shown);

    expect(result.map((n) => n.id)).toEqual(["shared", "per-instance"]);
    expect(result[0].data.configs).toEqual({ text: "new" });
    expect(result[0].selected).toBe(true);
    expect(result[1]).toBe(saved[1]);
  });
});
