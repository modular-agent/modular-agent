import type { InstanceInfo } from "tauri-plugin-modular-agent-api";

import { isFrameNode } from "$lib/frames";
import type { CanvasNode, PatchEdge } from "$lib/types";

import { edgeKey } from "./merge";

/** What names an instance within its patch: its frame and its id there. */
export type InstanceRef = Pick<InstanceInfo, "frame" | "id">;

/** An instance as one string, for a select value or an `{#each}` key. */
export function instanceKey(ref: InstanceRef): string {
  return `${ref.frame}\0${ref.id.lifetime}:${ref.id.value}`;
}

export function findInstance(
  instances: InstanceInfo[],
  ref: InstanceRef | null,
): InstanceInfo | undefined {
  if (!ref) return undefined;
  const key = instanceKey(ref);
  return instances.find((instance) => instanceKey(instance) === key);
}

/** The flow as an instance view starts from it: nothing selected. */
export function withoutSelection<T extends CanvasNode | PatchEdge>(items: T[]): T[] {
  return items.map((item) => (item.selected ? { ...item, selected: false } : item));
}

/**
 * `target` with the items already shown in place of their counterparts, so
 * that a node or edge that stays on the canvas keeps its object. Returns
 * `shown` itself when that leaves nothing changed.
 */
export function keepShown<T>(shown: T[], target: T[], key: (item: T) => string): T[] {
  const byKey = new Map(shown.map((item) => [key(item), item]));
  const kept = target.map((item) => byKey.get(key(item)) ?? item);
  const same = kept.length === shown.length && kept.every((item, i) => item === shown[i]);
  return same ? shown : kept;
}

/**
 * The nodes of the primary instance as they were set aside, taking the data
 * of those that stayed on the canvas (the modules outside the frame) from
 * there: it has the values they displayed in the meantime.
 */
export function restoreNodes(saved: CanvasNode[], shown: CanvasNode[]): CanvasNode[] {
  const shownData = new Map(shown.map((node) => [node.id, node.data]));
  return saved.map((node) => {
    const data = shownData.get(node.id);
    return data && data !== node.data ? ({ ...node, data } as CanvasNode) : node;
  });
}

type Flow = { nodes: CanvasNode[]; edges: PatchEdge[] };

/** What a frame shows in place of its modules: the flow of an instance's spec. */
export type ShownInstance = Flow & { frame: string };

/**
 * The canvas with some frames showing an instance. `patch` is the flow of the
 * patch's spec, and each of `shown` the flow of an instance's spec, of which
 * the copies in its frame are taken: they stand where the frame's modules do.
 *
 * A connection is drawn where a value travels. Between modules that show the
 * patch it is the patch's; one that touches a copy is the instance's, which
 * keeps the connections it was made with. An instance's spec names the
 * modules of the other frames by their ids in the patch, so the end in a
 * frame that shows an instance too is moved to that instance's copy.
 */
export function composeFlow(patch: Flow, shown: ShownInstance[]): Flow {
  const frames = new Set(shown.map((s) => s.frame));
  const inShownFrame = (node: CanvasNode) =>
    !isFrameNode(node) && node.data.frame != null && frames.has(node.data.frame);

  const copies = shown.map((s) =>
    s.nodes.filter((node) => !isFrameNode(node) && node.data.frame === s.frame),
  );
  const nodes = [...patch.nodes.filter((node) => !inShownFrame(node)), ...copies.flat()];
  const ids = new Set(nodes.map((node) => node.id));

  // id of a module of the patch -> id of the copy shown in its place
  const copyOf = new Map<string, string>();
  const copyByNode = new Map(
    copies.flat().map((copy) => [`${copy.data.frame}\0${copy.data.node_id}`, copy.id]),
  );
  for (const node of patch.nodes) {
    if (!inShownFrame(node)) continue;
    const copy = copyByNode.get(`${node.data.frame}\0${node.data.node_id}`);
    if (copy) copyOf.set(node.id, copy);
  }

  const edges = new Map<string, PatchEdge>();
  for (const edge of patch.edges) {
    if (ids.has(edge.source) && ids.has(edge.target)) edges.set(edgeKey(edge), edge);
  }
  shown.forEach((s, i) => {
    const own = new Set(copies[i].map((copy) => copy.id));
    for (const edge of s.edges) {
      if (!own.has(edge.source) && !own.has(edge.target)) continue;
      const source = copyOf.get(edge.source) ?? edge.source;
      const target = copyOf.get(edge.target) ?? edge.target;
      if (!ids.has(source) || !ids.has(target)) continue;
      const moved = source === edge.source && target === edge.target;
      const drawn = moved ? edge : { ...edge, source, target };
      const key = edgeKey(drawn);
      // Between two frames that show an instance, both instances list it.
      if (!edges.has(key)) edges.set(key, drawn);
    }
  });

  return { nodes, edges: [...edges.values()] };
}
