import type {
  InstanceId,
  InstanceInfo,
  ModuleDefinitions,
  PatchSides,
} from "tauri-plugin-modular-agent-api";

import type { PatchEdge, PatchNode } from "$lib/types";

import { connKey } from "./merge";

/** An instance id as one string, for a select value or an `{#each}` key. */
export function instanceKey(id: InstanceId): string {
  return `${id.lifetime}:${id.value}`;
}

export function findInstance(
  instances: InstanceInfo[],
  id: InstanceId | null,
): InstanceInfo | undefined {
  if (!id) return undefined;
  const key = instanceKey(id);
  return instances.find((instance) => instanceKey(instance.id) === key);
}

/** connKey()s of the connections that deliver nothing. */
export function invalidConnKeys(sides: PatchSides): Set<string> {
  return new Set(
    sides.invalid_connections.map((c) =>
      connKey(c.source, c.source_handle, c.target, c.target_handle),
    ),
  );
}

// The ring around the handle of an instance-side port, in px: with the 10px
// handle it is 18px across. A connection between two such ports is 14px wide
// (editor-canvas.svelte).
export const PORT_RING_GAP = 2;
export const PORT_RING_WIDTH = 2;

export type PortKind = "input" | "output";

export function portKey(nodeId: string, kind: PortKind, port: string): string {
  return `${nodeId}\0${kind}\0${port}`;
}

/**
 * portKey()s of the ports the shared modules among the nodes declare on the
 * instance side. The ports of a per-instance module are on that side too, and
 * are not listed here: which modules those are follows from the connections.
 */
export function declaredInstancePorts(nodes: PatchNode[], defs: ModuleDefinitions): Set<string> {
  const keys = new Set<string>();
  for (const node of nodes) {
    const def = defs[node.data.def_name];
    for (const port of def?.instance_inputs ?? []) keys.add(portKey(node.id, "input", port));
    for (const port of def?.instance_outputs ?? []) keys.add(portKey(node.id, "output", port));
  }
  return keys;
}

/** The flow as an instance view starts from it: nothing selected. */
export function withoutSelection<T extends PatchNode | PatchEdge>(items: T[]): T[] {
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
 * of those that stayed on the canvas (the shared modules) from there: it has
 * the values they displayed in the meantime.
 */
export function restoreNodes(saved: PatchNode[], shown: PatchNode[]): PatchNode[] {
  const shownData = new Map(shown.map((node) => [node.id, node.data]));
  return saved.map((node) => {
    const data = shownData.get(node.id);
    return data && data !== node.data ? { ...node, data } : node;
  });
}
