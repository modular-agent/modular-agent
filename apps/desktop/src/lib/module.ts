import { invoke } from "@tauri-apps/api/core";

import {
  type ModuleConfigSpec,
  type ModuleDefinition,
  type ModuleDefinitions,
  type ModuleSpec,
  type PatchInfo,
  type PatchSpec,
  type ConnectionSpec,
  getModuleDefinitions as getModuleDefinitionsAPI,
  getPatchInfos,
} from "tauri-plugin-modular-agent-api";

import { coreSettingsStore } from "./core-settings-store.svelte";
import { frameSpecToNode, positionInFrame } from "./frames";
import {
  getAutoStartPatches,
  getCoreSettings as getCoreSettingsUtils,
  setCoreSettings as setCoreSettingsUtils,
} from "./modular_agent";
import type {
  CanvasNode,
  PatchFlow,
  PatchEdge,
  PatchNode,
  CoreSettings,
  PatchInfoExt,
} from "./types";

export async function newPatchWithName(name: string): Promise<string> {
  return await invoke("new_patch_with_name_cmd", { name });
}

export async function savePatch(name: string, spec: PatchSpec): Promise<void> {
  await invoke("save_patch_cmd", { name, spec });
}

export async function saveAsPatch(name: string, spec: PatchSpec): Promise<string> {
  return await invoke("save_as_patch_cmd", { name, spec });
}

export async function importPatch(path: string, targetDir: string): Promise<string> {
  return await invoke("import_patch_cmd", { path, targetDir });
}

export async function startPatch(id: string): Promise<void> {
  await invoke("start_patch_cmd", { id });
}

export async function stopPatch(id: string): Promise<void> {
  await invoke("stop_patch_cmd", { id });
}

// Patch

export function patchToFlow(info: PatchInfo, spec: PatchSpec): PatchFlow {
  // Frames first: a module in a frame is placed relative to the frame's node.
  const frames = (spec.frames ?? []).map(frameSpecToNode);
  const nodes = spec.modules.map((module) => moduleSpecToNode(module, frames));

  // Create a map to retrieve available handles from node IDs
  const nodeHandles = new Map<string, { inputs: string[]; outputs: string[]; configs: string[] }>();

  nodes.forEach((node) => {
    const inputs = node.data.inputs ?? [];
    const outputs = node.data.outputs ?? [];
    const configs = Object.keys(node.data.configs ?? {});

    nodeHandles.set(node.id, { inputs, outputs, configs });
  });

  // Filter only valid connections
  const validConnections = spec.connections.filter((conn) => {
    const sourceNode = nodeHandles.get(conn.source);
    const targetNode = nodeHandles.get(conn.target);

    if (!sourceNode || !targetNode) return false;

    // Ensure that the source and target handles actually exist
    const isSourceValid =
      conn.source_handle === "err" || sourceNode.outputs.includes(conn.source_handle ?? "");
    const isTargetValid = conn.target_handle?.startsWith("config:")
      ? targetNode.configs.includes((conn.target_handle ?? "").substring(7))
      : targetNode.inputs.includes(conn.target_handle ?? "");

    return isSourceValid && isTargetValid;
  });

  // Patches saved before show_err was persisted lack it; without the handle,
  // Svelte Flow drops the err edge.
  const errSources = new Set(
    validConnections.filter((c) => c.source_handle === "err").map((c) => c.source),
  );
  for (const node of nodes) {
    if (errSources.has(node.id)) node.data.show_err = true;
  }

  const nodeDataMap = new Map(nodes.map((n) => [n.id, n.data]));

  return {
    id: info.id,
    name: info.name,
    nodes: [...frames, ...nodes],
    edges: validConnections.map((conn) =>
      connectionSpecToEdge(conn, nodeDataMap.get(conn.source)?.port_colors),
    ),
    running: info.running,
    viewport: spec.viewport,
  };
}

// Default node size from definition hints (grid-unit multipliers) × grid size,
// except for free_size definitions, whose hints are pixel values used as-is.
// Unknown definitions or missing hints fall back to one grid unit (120px for free_size).
export function defaultNodeSize(
  defName: string,
  gridSize: number,
): { width: number; height: number } {
  const hints = _moduleDefinitions?.[defName]?.hints;
  if (hints?.free_size === true) {
    const width = typeof hints.width === "number" && hints.width > 0 ? hints.width : 120;
    const height = typeof hints.height === "number" && hints.height > 0 ? hints.height : 120;
    return { width, height };
  }
  const hintWidth = typeof hints?.width === "number" && hints.width > 0 ? hints.width : 1;
  const hintHeight = typeof hints?.height === "number" && hints.height > 0 ? hints.height : 1;
  return { width: hintWidth * gridSize, height: hintHeight * gridSize };
}

/**
 * The node of a module. `nodes` are the ones on the canvas, which is where the
 * frame the module is in is looked up: its node becomes the parent.
 */
export function moduleSpecToNode(spec: ModuleSpec, nodes: CanvasNode[] = []): PatchNode {
  // Specs created outside the editor (MCP, hand-written JSON) may lack a size;
  // give them the same hints-based default as GUI-added nodes.
  const fallback =
    !spec.width || !spec.height
      ? defaultNodeSize(spec.def_name, coreSettingsStore.snapGridSize)
      : null;
  // Derived from the definition hint, never persisted to the spec.
  // -1001 instead of -1: xyflow's elevateNodesOnSelect adds +1000 to selected
  // nodes, so a selected background node lands at -1 and stays behind others.
  const background = _moduleDefinitions?.[spec.def_name]?.hints?.background === true;
  return {
    id: spec.id ?? crypto.randomUUID(),
    type: "module",
    data: { ...spec },
    ...positionInFrame({ x: spec.x ?? 0, y: spec.y ?? 0 }, spec.frame, nodes),
    width: spec.width || fallback?.width,
    height: spec.height || fallback?.height,
    ...(background ? { zIndex: -1001 } : {}),
  };
}

// Node color palette: raw value (number 1-7) → CSS color variable
export const NODE_COLOR_VALUES: Record<number, string> = {
  1: "var(--color-module-1)",
  2: "var(--color-module-2)",
  3: "var(--color-module-3)",
  4: "var(--color-module-4)",
  5: "var(--color-module-5)",
  6: "var(--color-module-6)",
  7: "var(--color-module-7)",
};

// Kind-based default color: module kind → CSS color variable
export const KIND_COLOR_VALUES: Record<string, string> = {
  default: "var(--color-module-4)",
  Channel: "var(--color-module-5)",
  Display: "var(--color-module-3)",
  Input: "var(--color-module-6)",
  UI: "var(--color-module-2)",
};

// Kind-based default color: module kind → palette index (numeric)
export const KIND_COLOR_DEFAULTS: Record<string, number> = {
  default: 4,
  Channel: 5,
  Display: 3,
  Input: 6,
  UI: 2,
};

/** Convert a raw color value (palette number or hex string) to a CSS color string. */
export function resolveColorCss(value: number | string | null | undefined): string | null {
  if (value == null) return null;
  if (typeof value === "number") return NODE_COLOR_VALUES[value] ?? null;
  if (typeof value === "string" && /^#[0-9a-fA-F]{6}$/.test(value)) return value;
  return null;
}

/** Resolve a node's title color as a CSS value (instance > hint > kind default). */
export function resolveNodeColor(data: ModuleSpec, moduleDef: ModuleDefinition | null): string {
  const c = resolveColorCss(data.color);
  if (c) return c;
  const h = moduleDef?.hints?.color;
  if (typeof h === "number" && NODE_COLOR_VALUES[h]) return NODE_COLOR_VALUES[h];
  return KIND_COLOR_VALUES[moduleDef?.kind ?? "default"] ?? KIND_COLOR_VALUES.default;
}

/** Resolve a node's background color (instance > hint); null means the default gray background. */
export function resolveNodeBgColor(
  data: ModuleSpec,
  moduleDef: ModuleDefinition | null,
): string | null {
  return resolveColorCss(data.bg_color) ?? resolveColorCss(moduleDef?.hints?.bg_color) ?? null;
}

/** Resolve a node's foreground (text) color (instance > hint); null means the theme default. */
export function resolveNodeFgColor(
  data: ModuleSpec,
  moduleDef: ModuleDefinition | null,
): string | null {
  return resolveColorCss(data.fg_color) ?? resolveColorCss(moduleDef?.hints?.fg_color) ?? null;
}

// Connection color mapping by source handle name (type-aware ports only)
const EDGE_COLOR_MAP: Record<string, string> = {
  default: "var(--color-connection-default)",
  // unit
  unit: "var(--color-module-2)",
  // boolean
  boolean: "var(--color-module-3)",
  // number
  integer: "var(--color-module-6)",
  number: "var(--color-module-6)",
  // string-like
  string: "var(--color-module-5)",
  text: "var(--color-module-5)",
  // object-like
  object: "var(--color-module-4)",
  doc: "var(--color-module-4)",
  message: "var(--color-module-4)",
  // image
  image: "var(--color-module-4)",
  // error
  err: "var(--color-module-1)",
};

export function getEdgeColor(sourceHandle: string | null | undefined): string | null {
  if (!sourceHandle) return null;
  let color = EDGE_COLOR_MAP[sourceHandle];
  if (color) return color;
  // Plural fallback: "messages" -> "message", "strings" -> "string"
  if (sourceHandle.endsWith("s")) {
    color = EDGE_COLOR_MAP[sourceHandle.slice(0, -1)];
  }
  return color ?? EDGE_COLOR_MAP["default"];
}

export function connectionSpecToEdge(
  connection: ConnectionSpec,
  sourcePortColors?: Record<string, number | string> | null,
): PatchEdge {
  let color: string | null = null;
  if (sourcePortColors && connection.source_handle && connection.source_handle !== "err") {
    color = resolveColorCss(sourcePortColors[connection.source_handle]);
  }
  if (!color) color = getEdgeColor(connection.source_handle);
  // The editor has no control for these yet; the edge carries them so that
  // undoing a delete or pasting a copy puts the connection back as it was.
  const { policy, capacity } = connection;
  const data = {
    ...(policy != null ? { policy } : {}),
    ...(capacity != null ? { capacity } : {}),
  };
  return {
    id: crypto.randomUUID(),
    source: connection.source,
    sourceHandle: connection.source_handle,
    target: connection.target,
    targetHandle: connection.target_handle,
    ...(color ? { style: `stroke: ${color};` } : {}),
    ...(Object.keys(data).length > 0 ? { data } : {}),
  };
}

export function edgeToConnectionSpec(edge: PatchEdge): ConnectionSpec {
  const { policy, capacity } = (edge.data ?? {}) as Pick<ConnectionSpec, "policy" | "capacity">;
  return {
    source: edge.source,
    source_handle: edge.sourceHandle ?? null,
    target: edge.target,
    target_handle: edge.targetHandle ?? null,
    ...(policy != null ? { policy } : {}),
    ...(capacity != null ? { capacity } : {}),
  };
}

// display

export function inferTypeForDisplay(spec: ModuleConfigSpec | undefined, value: any): string {
  let ty = spec?.type;
  if (ty !== undefined && ty !== null && ty !== "*") {
    return ty;
  }

  if (value === undefined) {
    return "undefined";
  } else if (value === null) {
    return "null";
  } else if (typeof value === "boolean") {
    return "boolean";
  } else if (Number.isInteger(value)) {
    return "integer";
  } else if (typeof value === "number") {
    return "number";
  } else if (typeof value === "string") {
    if (value.startsWith("data:image/")) {
      return "image";
    } else if (value.includes("\n")) {
      return "text";
    } else {
      return "string";
    }
  } else if (Array.isArray(value)) {
    let tys = new Set<string>();
    for (const v of value) {
      tys.add(inferTypeForDisplay({} as ModuleConfigSpec, v));
    }
    if (tys.size === 1) {
      return tys.values().next().value ?? "object";
    }
    if (tys.has("message")) {
      return "messages";
    }
    if (tys.has("text")) {
      return "text";
    }
    return tys.values().next().value ?? "object";
  } else if (typeof value === "object") {
    // A real Message always carries `role` (core serializer writes it
    // unconditionally); `content` alone is not enough — search results,
    // scraped pages, etc. also have a `content` field.
    if (
      value?.content !== undefined &&
      (typeof value.role === "string" || typeof value.type === "string")
    ) {
      return "message";
    } else {
      return "object";
    }
  }
  return "object";
}

// Globals

let _coreSettings: CoreSettings | null = null;
let _moduleDefinitions: ModuleDefinitions | null = null;

export function getCoreSettings(): CoreSettings {
  if (!_coreSettings) {
    throw new Error("getCoreSettings() called before initGlobals()");
  }
  return _coreSettings;
}

export async function setCoreSettings(newSettings: Partial<CoreSettings>) {
  _coreSettings = { ..._coreSettings!, ...newSettings };
  coreSettingsStore.update(_coreSettings);
  await setCoreSettingsUtils(newSettings);
}

export function getModuleDefinitions(): ModuleDefinitions {
  if (!_moduleDefinitions) {
    throw new Error("getModuleDefinitions() called before initGlobals()");
  }
  return _moduleDefinitions;
}

export async function loadPatchInfos(): Promise<PatchInfoExt[]> {
  const patchInfos = (await getPatchInfos()) as PatchInfoExt[];
  const auto_start_patches = await getAutoStartPatches();
  return patchInfos.map((s) =>
    auto_start_patches.includes(s.name) ? { ...s, run_on_start: true } : s,
  );
}

export async function initGlobals() {
  _coreSettings = await getCoreSettingsUtils();
  _moduleDefinitions = await getModuleDefinitionsAPI();
  coreSettingsStore.update(_coreSettings);
}
