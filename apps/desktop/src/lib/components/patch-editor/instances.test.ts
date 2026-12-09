import type { InstanceInfo } from "tauri-plugin-modular-agent-api";
import { describe, expect, it } from "vitest";

import { frameSpecToNode } from "$lib/frames";
import type { PatchEdge, PatchNode } from "$lib/types";

import {
  composeFlow,
  findInstance,
  instanceKey,
  keepShown,
  restoreNodes,
  withoutSelection,
} from "./instances";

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

describe("composeFlow", () => {
  function member(id: string, nodeId: string, frame: string): PatchNode {
    return {
      id,
      position: { x: 0, y: 0 },
      parentId: `frame:${frame}`,
      data: { id, node_id: nodeId, def_name: "test_module", frame },
    };
  }

  function edge(source: string, target: string): PatchEdge {
    return { id: `${source}-${target}`, source, sourceHandle: "out", target, targetHandle: "in" };
  }

  function ends(edges: PatchEdge[]): string[] {
    return edges.map((e) => `${e.source}>${e.target}`).sort();
  }

  const frames = [frameSpecToNode({ id: "f1" }), frameSpecToNode({ id: "f2" })];
  const outside = node("1");
  const a = member("2", "na", "f1");
  const b = member("3", "nb", "f2");
  const patch = {
    nodes: [...frames, outside, a, b],
    edges: [edge("1", "2"), edge("2", "3")],
  };

  // What core lists for an instance of f1: its copy, and the modules the
  // patch has outside f1 under their own ids.
  const copyA = member("10", "na", "f1");
  const ofF1 = {
    frame: "f1",
    nodes: [...frames, outside, copyA, b],
    edges: [edge("1", "10"), edge("10", "3")],
  };
  const copyB = member("20", "nb", "f2");
  const ofF2 = {
    frame: "f2",
    nodes: [...frames, outside, a, copyB],
    edges: [edge("1", "2"), edge("2", "20")],
  };

  it("is the patch when no frame shows an instance", () => {
    const flow = composeFlow(patch, []);
    expect(flow.nodes).toEqual(patch.nodes);
    expect(ends(flow.edges)).toEqual(["1>2", "2>3"]);
  });

  it("puts the copies of one frame in place of its modules and leaves the rest", () => {
    const flow = composeFlow(patch, [ofF1]);
    expect(flow.nodes.map((n) => n.id)).toEqual(["frame:f1", "frame:f2", "1", "3", "10"]);
    expect(flow.nodes[2]).toBe(outside);
    expect(flow.nodes[3]).toBe(b);
    expect(ends(flow.edges)).toEqual(["10>3", "1>10"]);
  });

  it("joins the copies of two frames that both show an instance", () => {
    const flow = composeFlow(patch, [ofF1, ofF2]);
    expect(flow.nodes.map((n) => n.id)).toEqual(["frame:f1", "frame:f2", "1", "10", "20"]);
    expect(ends(flow.edges)).toEqual(["10>20", "1>10"]);
  });

  it("keeps the frames ahead of the modules", () => {
    const flow = composeFlow(patch, [ofF2]);
    expect(flow.nodes.slice(0, 2)).toEqual(frames);
  });

  it("drops a copy's connection to a module the canvas does not have", () => {
    const stale = { ...ofF1, edges: [edge("1", "10"), edge("10", "99")] };
    expect(ends(composeFlow(patch, [stale]).edges)).toEqual(["1>10"]);
  });
});
