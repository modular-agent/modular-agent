import type { InstanceInfo } from "tauri-plugin-modular-agent-api";
import { describe, expect, it } from "vitest";

import type { PatchNode } from "$lib/types";

import { findInstance, instanceKey, keepShown, restoreNodes, withoutSelection } from "./instances";

function node(id: string, configs: Record<string, any> = {}, selected = false): PatchNode {
  return {
    id,
    position: { x: 0, y: 0 },
    selected,
    data: { id, def_name: "test_module", configs },
  };
}

describe("findInstance", () => {
  const instances: InstanceInfo[] = [
    { frame: "f1", id: { lifetime: "persistent", value: "a" }, stale: false, modules: {} },
    { frame: "f1", id: { lifetime: "scoped", value: "a" }, stale: true, modules: {} },
    { frame: "f2", id: { lifetime: "persistent", value: "a" }, stale: true, modules: {} },
  ];
  const a = { lifetime: "persistent", value: "a" } as const;

  it("tells a persistent instance from a scoped one with the same value", () => {
    const scoped = { frame: "f1", id: { lifetime: "scoped", value: "a" } } as const;
    expect(findInstance(instances, scoped)).toBe(instances[1]);
    expect(instanceKey(instances[0])).not.toBe(instanceKey(instances[1]));
  });

  it("tells the instances two frames have for the same key apart", () => {
    expect(findInstance(instances, { frame: "f1", id: a })).toBe(instances[0]);
    expect(findInstance(instances, { frame: "f2", id: a })).toBe(instances[2]);
  });

  it("finds nothing for the primary instance or a released one", () => {
    expect(findInstance(instances, null)).toBeUndefined();
    expect(findInstance(instances, { frame: "f3", id: a })).toBeUndefined();
    const b = { lifetime: "persistent", value: "b" } as const;
    expect(findInstance(instances, { frame: "f1", id: b })).toBeUndefined();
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
    const shown = [node("outside", { text: "displayed" }), node("framed")];
    const target = [node("outside"), node("copy")];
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
    const saved = [node("outside", { text: "old" }, true), node("framed", { n: 1 })];
    const shown = [node("outside", { text: "new" }), node("copy", { n: 2 })];
    const result = restoreNodes(saved, shown);

    expect(result.map((n) => n.id)).toEqual(["outside", "framed"]);
    expect(result[0].data.configs).toEqual({ text: "new" });
    expect(result[0].selected).toBe(true);
    expect(result[1]).toBe(saved[1]);
  });
});
