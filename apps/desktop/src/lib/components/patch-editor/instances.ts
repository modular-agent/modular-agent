import type { InstanceInfo } from "tauri-plugin-modular-agent-api";

import type { PatchEdge, PatchNode } from "$lib/types";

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
 * of those that stayed on the canvas (the modules outside the frame) from
 * there: it has the values they displayed in the meantime.
 */
export function restoreNodes(saved: PatchNode[], shown: PatchNode[]): PatchNode[] {
  const shownData = new Map(shown.map((node) => [node.id, node.data]));
  return saved.map((node) => {
    const data = shownData.get(node.id);
    return data && data !== node.data ? { ...node, data } : node;
  });
}
