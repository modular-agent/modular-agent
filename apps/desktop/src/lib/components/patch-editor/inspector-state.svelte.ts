import type { ModuleConfigSpec, ModuleDefinition } from "tauri-plugin-modular-agent-api";

/** Per-instance visual/metadata attributes stored in ModuleSpec extensions. */
export const EXTENSION_KEYS = ["color", "port_colors", "bg_color", "fg_color"] as const;

export class InspectorState {
  // Display data (synced by EditorState)
  nodeId = $state<string | null>(null);
  /** The node's id within its patch, kept across loads (`nodeId` is the runtime id). */
  patchNodeId = $state<string | null>(null);
  defName = $state("");
  title = $state<string | null>(null);
  moduleDef = $state<ModuleDefinition | null>(null);
  disabled = $state(false);
  showErr = $state(false);
  configs = $state<Record<string, any>>({});
  configSpecs = $state<Record<string, ModuleConfigSpec>>({});
  inputs = $state<string[]>([]);
  outputs = $state<string[]>([]);
  selectedCount = $state(0);
  extensions = $state<Record<string, any>>({});

  // Action callbacks (set by EditorState)
  onUpdateConfig: ((key: string, value: any) => void) | null = $state(null);
  onUpdateExtension: ((key: string, value: any) => void) | null = $state(null);

  get hasSelection(): boolean {
    return this.nodeId !== null;
  }

  get displayTitle(): string {
    return this.title ?? this.moduleDef?.title ?? this.defName;
  }
}
