import { toast } from "svelte-sonner";
import {
  addModule,
  addModulesAndConnections,
  addConnection,
  getModuleSpec,
  newModuleSpec,
  removeModule,
  removeConnection,
  setModuleConfigs,
  startModule,
  stopModule,
  updateModuleSpec,
  type ModuleSpec,
} from "tauri-plugin-modular-agent-api";

import {
  moduleSpecToNode,
  connectionSpecToEdge,
  defaultNodeSize,
  edgeToConnectionSpec,
  getEdgeColor,
  resolveColorCss,
} from "$lib/module";
import type { PatchNode, PatchEdge } from "$lib/types";

import type { EditorState } from "./context.svelte";
import { connKey } from "./merge";

// --- Command interface ---

export interface Command {
  readonly label: string;
  execute(editor: EditorState): Promise<void>;
  undo(editor: EditorState): Promise<void>;
  /** Remap a node/edge ID when another command's execute/undo re-creates entities with new IDs. */
  remapId?(oldId: string, newId: string): void;
  /**
   * React to modules/connections removed by an external edit. May trim internal
   * deltas in place. Return false to discard the command from the history.
   */
  pruneExternalRemovals?(removedModuleIds: Set<string>, removedConnKeys: Set<string>): boolean;
}

// --- Helper ---

export function nodeToModuleSpec(node: PatchNode): ModuleSpec {
  return {
    ...node.data,
    id: node.id,
    x: node.position.x,
    y: node.position.y,
    width: node.width ?? node.measured?.width,
    height: node.height ?? node.measured?.height,
  };
}

// --- CommandHistory ---

const COALESCE_WINDOW_MS = 500;

export class CommandHistory {
  undoStack = $state.raw<Command[]>([]);
  redoStack = $state.raw<Command[]>([]);
  /** Index into the undo stack marking the last-saved position. -1 = unreachable (permanently dirty until next save). */
  savedIndex = $state(0);

  // A cached history outlives its editor. Getters keep reading current state
  // after the component that would own a $derived has been destroyed.
  get canUndo(): boolean {
    return this.undoStack.length > 0;
  }

  get canRedo(): boolean {
    return this.redoStack.length > 0;
  }

  get dirty(): boolean {
    return this.undoStack.length !== this.savedIndex;
  }

  executing = false;
  /**
   * Monotonic counter of local mutations (command execute/undo/redo/push).
   * The external merge snapshots it before fetching backend state and aborts
   * if it changed, so a stale snapshot never overwrites a local edit that
   * completed while the fetch was in flight.
   */
  mutationSeq = 0;
  private lastPushTime = 0;
  private maxLength: number;
  /** Temporary storage for ID remaps reported by commands during execute/undo. */
  pendingRemaps: Array<{ oldId: string; newId: string }> = [];

  constructor(maxLength: number) {
    this.maxLength = maxLength;
  }

  setMaxLength(newLength: number) {
    if (newLength === this.maxLength) return;
    this.maxLength = newLength;
    this.trimUndo();
  }

  markSaved() {
    this.savedIndex = this.undoStack.length;
  }

  async executeAndPush(editor: EditorState, cmd: Command): Promise<void> {
    if (this.executing) return;
    this.executing = true;
    try {
      await cmd.execute(editor);
      if (this.savedIndex > this.undoStack.length) this.savedIndex = -1;
      this.undoStack = [...this.undoStack, cmd];
      this.trimUndo();
      this.redoStack = [];
      this.lastPushTime = Date.now();
    } finally {
      this.mutationSeq++;
      this.executing = false;
    }
  }

  /** Push a command that was already executed (for operations where SvelteFlow handles the initial execution). */
  push(cmd: Command): void {
    this.mutationSeq++;
    if (this.savedIndex > this.undoStack.length) this.savedIndex = -1;
    this.undoStack = [...this.undoStack, cmd];
    this.trimUndo();
    this.redoStack = [];
    this.lastPushTime = Date.now();
  }

  /** Push with coalescing for config changes. If the last command is an UpdateConfigCommand for the same node+key within the window, merge instead of pushing. */
  pushCoalescing(cmd: UpdateConfigCommand): void {
    this.mutationSeq++;
    const now = Date.now();
    if (this.undoStack.length > 0 && now - this.lastPushTime < COALESCE_WINDOW_MS) {
      const last = this.undoStack[this.undoStack.length - 1];
      if (
        last instanceof UpdateConfigCommand &&
        last.nodeId === cmd.nodeId &&
        last.key === cmd.key
      ) {
        // Merge: keep original oldValue/oldConfigs, update newValue/newConfigs
        last.newValue = cmd.newValue;
        last.newConfigs = cmd.newConfigs;
        // Content changed at same stack length — invalidate if it was the save point
        if (this.savedIndex === this.undoStack.length) this.savedIndex = -1;
        this.lastPushTime = now;
        return;
      }
    }
    if (this.savedIndex > this.undoStack.length) this.savedIndex = -1;
    this.undoStack = [...this.undoStack, cmd];
    this.trimUndo();
    this.redoStack = [];
    this.lastPushTime = now;
  }

  async undo(editor: EditorState): Promise<boolean> {
    if (this.executing || this.undoStack.length === 0) return false;
    this.executing = true;
    const cmd = this.undoStack[this.undoStack.length - 1];
    try {
      this.pendingRemaps = [];
      await cmd.undo(editor);
      this.undoStack = this.undoStack.slice(0, -1);
      this.redoStack = [...this.redoStack, cmd];
      this.propagateRemaps(this.undoStack);
      return true;
    } catch (e) {
      console.error("Undo failed:", cmd.label, e);
      this.clear();
      toast.error("Undo failed", { description: String(e) });
      return false;
    } finally {
      this.mutationSeq++;
      this.executing = false;
    }
  }

  async redo(editor: EditorState): Promise<boolean> {
    if (this.executing || this.redoStack.length === 0) return false;
    this.executing = true;
    const cmd = this.redoStack[this.redoStack.length - 1];
    try {
      this.pendingRemaps = [];
      await cmd.execute(editor);
      this.redoStack = this.redoStack.slice(0, -1);
      this.undoStack = [...this.undoStack, cmd];
      this.trimUndo();
      this.propagateRemaps(this.redoStack);
      return true;
    } catch (e) {
      console.error("Redo failed:", cmd.label, e);
      this.clear();
      toast.error("Redo failed", { description: String(e) });
      return false;
    } finally {
      this.mutationSeq++;
      this.executing = false;
    }
  }

  clear() {
    this.undoStack = [];
    this.redoStack = [];
    this.savedIndex = -1;
  }

  /**
   * Drop commands that reference modules/connections removed by an external
   * edit, so undo/redo never tries to touch entities that no longer exist.
   * Commands without pruneExternalRemovals are unaffected.
   */
  reconcileExternalChange(
    removedModuleIds: Set<string>,
    removedConnKeys: Set<string>,
    alreadySaved: boolean,
  ): void {
    if (!alreadySaved) this.savedIndex = -1;
    if (removedModuleIds.size === 0 && removedConnKeys.size === 0) return;
    const keep = (c: Command) =>
      c.pruneExternalRemovals?.(removedModuleIds, removedConnKeys) ?? true;
    // Pruning a command before the save point shifts it by one. Preserve
    // later local edits, including the ability to undo them back to clean.
    const savedIndex = this.savedIndex;
    const filter = (commands: Command[], offset: number) =>
      commands.filter((cmd, i) => {
        if (keep(cmd)) return true;
        if (offset + i < savedIndex) this.savedIndex--;
        return false;
      });
    const undoLength = this.undoStack.length;
    this.undoStack = filter(this.undoStack, 0);
    this.redoStack = filter([...this.redoStack].reverse(), undoLength).reverse();
  }

  private trimUndo() {
    if (this.undoStack.length > this.maxLength) {
      const removed = this.undoStack.length - this.maxLength;
      if (this.savedIndex < removed) {
        this.savedIndex = -1;
      } else {
        this.savedIndex -= removed;
      }
      this.undoStack = this.undoStack.slice(-this.maxLength);
    }
  }

  private propagateRemaps(stack: Command[]) {
    if (this.pendingRemaps.length === 0) return;
    for (const { oldId, newId } of this.pendingRemaps) {
      for (const c of stack) {
        c.remapId?.(oldId, newId);
      }
    }
  }
}

// --- Command classes ---

// ── AddModuleCommand ──

export class AddModuleCommand implements Command {
  readonly label = "Add Module";
  private node: PatchNode | null = null;

  constructor(
    private patchId: string,
    private moduleName: string,
    private flowPos: { x: number; y: number },
  ) {}

  async execute(editor: EditorState) {
    const prevNodeId = this.node?.id;
    const spec = await newModuleSpec(this.moduleName);
    spec.x = this.flowPos.x;
    spec.y = this.flowPos.y;
    if (!spec.width || !spec.height) {
      const size = defaultNodeSize(this.moduleName, editor.snapGridSize);
      spec.width = spec.width || size.width;
      spec.height = spec.height || size.height;
    }
    const id = await addModule(this.patchId, spec);
    spec.id = id;
    // Re-fetch the constructed spec: the module's new() may have added dynamic
    // configs/ports that the local spec lacks.
    const actual = await getModuleSpec(id).catch(() => null);
    this.node = moduleSpecToNode(actual ?? spec);
    editor.nodes = [...editor.nodes, this.node];
    if (editor.running && !this.node.data.disabled) {
      await startModule(this.node.id).catch((e) => {
        console.error("Failed to start module:", e);
        toast.error("Module added but failed to start", { description: String(e) });
      });
    }
    // Report ID remap for redo case (backend assigned a new ID)
    if (prevNodeId && prevNodeId !== id) {
      editor.history.pendingRemaps.push({ oldId: prevNodeId, newId: id });
    }
  }

  async undo(editor: EditorState) {
    if (!this.node) return;
    // Remove connected edges first
    const connectedEdges = editor.edges.filter(
      (e) => e.source === this.node!.id || e.target === this.node!.id,
    );
    for (const e of connectedEdges) {
      await removeConnection(this.patchId, edgeToConnectionSpec(e)).catch(() => {});
    }
    await removeModule(this.patchId, this.node.id);
    editor.nodes = editor.nodes.filter((n) => n.id !== this.node!.id);
    editor.edges = editor.edges.filter(
      (e) => e.source !== this.node!.id && e.target !== this.node!.id,
    );
  }

  remapId(oldId: string, newId: string) {
    if (this.node && this.node.id === oldId) {
      this.node = { ...this.node, id: newId, data: { ...this.node.data, id: newId } };
    }
  }

  pruneExternalRemovals(removedModuleIds: Set<string>): boolean {
    return this.node === null || !removedModuleIds.has(this.node.id);
  }
}

// ── DeleteCommand ──

export class DeleteCommand implements Command {
  label: string;
  private deletedNodes: PatchNode[];
  private deletedEdges: PatchEdge[];

  constructor(
    private patchId: string,
    deletedNodes: PatchNode[],
    deletedEdges: PatchEdge[],
    label?: string,
  ) {
    this.label = label ?? "Delete";
    // Deep copy to prevent stale references
    this.deletedNodes = deletedNodes.map((n) => ({
      ...n,
      data: { ...n.data },
      position: { ...n.position },
    }));
    this.deletedEdges = deletedEdges.map((e) => ({ ...e }));
  }

  async execute(editor: EditorState) {
    // Remove edges first, then nodes
    for (const e of this.deletedEdges) {
      await removeConnection(this.patchId, edgeToConnectionSpec(e)).catch(() => {});
    }
    for (const n of this.deletedNodes) {
      await removeModule(this.patchId, n.id).catch(() => {});
    }
    const nodeIds = new Set(this.deletedNodes.map((n) => n.id));
    const edgeIds = new Set(this.deletedEdges.map((e) => e.id));
    editor.nodes = editor.nodes.filter((n) => !nodeIds.has(n.id));
    editor.edges = editor.edges.filter((e) => !edgeIds.has(e.id));
  }

  async undo(editor: EditorState) {
    const specs = this.deletedNodes.map(nodeToModuleSpec);
    const connSpecs = this.deletedEdges.map(edgeToConnectionSpec);
    const [addedModules, addedConns] = await addModulesAndConnections(
      this.patchId,
      specs,
      connSpecs,
    );

    // Build ID mapping (backend preserves array order)
    const oldToNewId = new Map<string, string>();
    for (let i = 0; i < specs.length && i < addedModules.length; i++) {
      if (specs[i].id && addedModules[i].id) {
        oldToNewId.set(specs[i].id!, addedModules[i].id!);
      }
    }

    // Report ID remaps for other commands in the stack
    for (const [oldId, newId] of oldToNewId) {
      if (oldId !== newId) {
        editor.history.pendingRemaps.push({ oldId, newId });
      }
    }

    // Rebuild nodes/edges from returned specs
    const newNodes = addedModules.map(moduleSpecToNode);
    const allNodes = [...editor.nodes, ...newNodes];
    const nodeDataMap = new Map(allNodes.map((n) => [n.id, n.data]));
    const newEdges = addedConns.map((conn) =>
      connectionSpecToEdge(conn, nodeDataMap.get(conn.source)?.port_colors),
    );

    editor.nodes = allNodes;
    editor.edges = [...editor.edges, ...newEdges];

    // Update internal references for future redo
    this.deletedNodes = newNodes.map((n) => ({
      ...n,
      data: { ...n.data },
      position: { ...n.position },
    }));
    this.deletedEdges = newEdges.map((e) => ({ ...e }));

    // Start modules if patch is running
    if (editor.running) {
      for (const n of newNodes) {
        if (!n.data.disabled) {
          await startModule(n.id).catch(() => {});
        }
      }
    }
  }

  remapId(oldId: string, newId: string) {
    this.deletedNodes = this.deletedNodes.map((n) =>
      n.id === oldId
        ? { ...n, id: newId, data: { ...n.data, id: newId }, position: { ...n.position } }
        : n,
    );
    this.deletedEdges = this.deletedEdges.map((e) => {
      const updated = { ...e };
      let changed = false;
      if (e.source === oldId) {
        updated.source = newId;
        changed = true;
      }
      if (e.target === oldId) {
        updated.target = newId;
        changed = true;
      }
      return changed ? updated : e;
    });
  }

  pruneExternalRemovals(removedModuleIds: Set<string>, removedConnKeys: Set<string>): boolean {
    // Both endpoints of saved edges matter: undo must not re-create an edge
    // pointing at an externally-removed neighbor.
    if (this.deletedNodes.some((n) => removedModuleIds.has(n.id))) return false;
    if (
      this.deletedEdges.some(
        (e) => removedModuleIds.has(e.source) || removedModuleIds.has(e.target),
      )
    )
      return false;
    // Drop saved edges whose connection was removed externally (endpoints
    // surviving), so undo/redo cannot resurrect the deleted connection.
    this.deletedEdges = this.deletedEdges.filter(
      (e) => !removedConnKeys.has(connKey(e.source, e.sourceHandle, e.target, e.targetHandle)),
    );
    return true;
  }
}

// ── CutCommand ──

export class CutCommand extends DeleteCommand {
  constructor(patchId: string, deletedNodes: PatchNode[], deletedEdges: PatchEdge[]) {
    super(patchId, deletedNodes, deletedEdges, "Cut");
  }
}

// ── AddConnectionCommand ──

export class AddConnectionCommand implements Command {
  readonly label = "Add Connection";
  private edge: PatchEdge;

  constructor(
    private patchId: string,
    edge: PatchEdge,
  ) {
    this.edge = { ...edge };
  }

  async execute(editor: EditorState) {
    // Redo: create edge with new ID + backend call + add to edges
    const srcNode = editor.nodes.find((n) => n.id === this.edge.source);
    const portColors = srcNode?.data.port_colors;
    let color: string | null = null;
    if (portColors && this.edge.sourceHandle && this.edge.sourceHandle !== "err") {
      color = resolveColorCss(portColors[this.edge.sourceHandle]);
    }
    if (!color) color = getEdgeColor(this.edge.sourceHandle);
    const newEdge: PatchEdge = {
      id: crypto.randomUUID(),
      source: this.edge.source,
      sourceHandle: this.edge.sourceHandle,
      target: this.edge.target,
      targetHandle: this.edge.targetHandle,
      ...(color ? { style: `stroke: ${color};` } : {}),
    };
    await addConnection(this.patchId, edgeToConnectionSpec(newEdge));
    editor.edges = [...editor.edges, newEdge];
    this.edge = { ...newEdge };
  }

  async undo(editor: EditorState) {
    await removeConnection(this.patchId, edgeToConnectionSpec(this.edge));
    editor.edges = editor.edges.filter((e) => e.id !== this.edge.id);
  }

  remapId(oldId: string, newId: string) {
    const updated = { ...this.edge };
    let changed = false;
    if (this.edge.source === oldId) {
      updated.source = newId;
      changed = true;
    }
    if (this.edge.target === oldId) {
      updated.target = newId;
      changed = true;
    }
    if (changed) this.edge = updated;
  }

  pruneExternalRemovals(removedModuleIds: Set<string>, removedConnKeys: Set<string>): boolean {
    if (removedModuleIds.has(this.edge.source) || removedModuleIds.has(this.edge.target))
      return false;
    return !removedConnKeys.has(
      connKey(this.edge.source, this.edge.sourceHandle, this.edge.target, this.edge.targetHandle),
    );
  }
}

// ── MoveNodesCommand ──

export type NodePositionDelta = {
  id: string;
  oldPosition: { x: number; y: number };
  newPosition: { x: number; y: number };
};

export class MoveNodesCommand implements Command {
  readonly label: string;

  constructor(
    private deltas: NodePositionDelta[],
    label?: string,
  ) {
    this.label = label ?? "Move";
  }

  async execute(editor: EditorState) {
    for (const d of this.deltas) {
      editor.props.svelteFlow.updateNode(d.id, {
        position: { x: d.newPosition.x, y: d.newPosition.y },
      });
      await updateModuleSpec(d.id, { x: d.newPosition.x, y: d.newPosition.y });
    }
  }

  async undo(editor: EditorState) {
    for (const d of this.deltas) {
      editor.props.svelteFlow.updateNode(d.id, {
        position: { x: d.oldPosition.x, y: d.oldPosition.y },
      });
      await updateModuleSpec(d.id, { x: d.oldPosition.x, y: d.oldPosition.y });
    }
  }

  remapId(oldId: string, newId: string) {
    this.deltas = this.deltas.map((d) => (d.id === oldId ? { ...d, id: newId } : d));
  }

  pruneExternalRemovals(removedModuleIds: Set<string>): boolean {
    this.deltas = this.deltas.filter((d) => !removedModuleIds.has(d.id));
    return this.deltas.length > 0;
  }
}

// ── ResizeNodeCommand ──

export class ResizeNodeCommand implements Command {
  readonly label = "Resize";

  constructor(
    private nodeId: string,
    private oldWidth: number | undefined,
    private oldHeight: number | undefined,
    private newWidth: number,
    private newHeight: number,
  ) {}

  async execute(editor: EditorState) {
    editor.props.svelteFlow.updateNode(this.nodeId, {
      width: this.newWidth,
      height: this.newHeight,
    });
    await updateModuleSpec(this.nodeId, { width: this.newWidth, height: this.newHeight });
  }

  async undo(editor: EditorState) {
    editor.props.svelteFlow.updateNode(this.nodeId, {
      width: this.oldWidth,
      height: this.oldHeight,
    });
    await updateModuleSpec(this.nodeId, {
      width: this.oldWidth ?? null,
      height: this.oldHeight ?? null,
    });
  }

  remapId(oldId: string, newId: string) {
    if (this.nodeId === oldId) this.nodeId = newId;
  }

  pruneExternalRemovals(removedModuleIds: Set<string>): boolean {
    return !removedModuleIds.has(this.nodeId);
  }
}

// ── PasteCommand ──

export class PasteCommand implements Command {
  readonly label = "Paste";
  private pastedNodes: PatchNode[];
  private pastedEdges: PatchEdge[];

  constructor(
    private patchId: string,
    private moduleSpecs: ModuleSpec[],
    private connectionSpecs: {
      source: string;
      source_handle: string | null;
      target: string;
      target_handle: string | null;
    }[],
  ) {
    this.pastedNodes = [];
    this.pastedEdges = [];
  }

  async execute(editor: EditorState) {
    const prevPastedNodes = this.pastedNodes;

    const [addedModules, addedConns] = await addModulesAndConnections(
      this.patchId,
      this.moduleSpecs,
      this.connectionSpecs,
    );

    if (addedModules.length === 0 && addedConns.length === 0) return;

    // Deselect existing nodes/edges
    const { updateNode, updateEdge } = editor.props.svelteFlow;
    editor.nodes.forEach((n) => {
      if (n.selected) updateNode(n.id, { selected: false });
    });
    editor.edges.forEach((e) => {
      if (e.selected) updateEdge(e.id, { selected: false });
    });

    const newNodes: PatchNode[] = [];
    for (const a of addedModules) {
      const node = moduleSpecToNode(a);
      node.selected = true;
      newNodes.push(node);
    }

    const allNodes = [...editor.nodes, ...newNodes];
    const nodeDataMap = new Map(allNodes.map((n) => [n.id, n.data]));
    const newEdges: PatchEdge[] = [];
    for (const conn of addedConns) {
      const edge = connectionSpecToEdge(conn, nodeDataMap.get(conn.source)?.port_colors);
      edge.selected = true;
      newEdges.push(edge);
    }

    editor.nodes = allNodes;
    editor.edges = [...editor.edges, ...newEdges];

    // Update internal references for undo
    this.pastedNodes = newNodes;
    this.pastedEdges = newEdges;

    // Report ID remaps (redo case: IDs differ from previous execution)
    for (let i = 0; i < prevPastedNodes.length && i < newNodes.length; i++) {
      if (prevPastedNodes[i].id !== newNodes[i].id) {
        editor.history.pendingRemaps.push({
          oldId: prevPastedNodes[i].id,
          newId: newNodes[i].id,
        });
      }
    }

    // Update specs for next redo (with new IDs)
    this.moduleSpecs = newNodes.map(nodeToModuleSpec);
    this.connectionSpecs = newEdges.map(edgeToConnectionSpec);

    if (editor.running) {
      for (const node of newNodes) {
        if (!node.data.disabled) {
          await startModule(node.id).catch((e) => {
            console.error("Failed to start pasted module:", e);
          });
        }
      }
    }
  }

  async undo(editor: EditorState) {
    for (const e of this.pastedEdges) {
      await removeConnection(this.patchId, edgeToConnectionSpec(e)).catch(() => {});
    }
    for (const n of this.pastedNodes) {
      await removeModule(this.patchId, n.id).catch(() => {});
    }
    const nodeIds = new Set(this.pastedNodes.map((n) => n.id));
    const edgeIds = new Set(this.pastedEdges.map((e) => e.id));
    editor.nodes = editor.nodes.filter((n) => !nodeIds.has(n.id));
    editor.edges = editor.edges.filter((e) => !edgeIds.has(e.id));
  }

  remapId(oldId: string, newId: string) {
    this.pastedNodes = this.pastedNodes.map((n) =>
      n.id === oldId
        ? { ...n, id: newId, data: { ...n.data, id: newId }, position: { ...n.position } }
        : n,
    );
    this.pastedEdges = this.pastedEdges.map((e) => {
      const updated = { ...e };
      let changed = false;
      if (e.source === oldId) {
        updated.source = newId;
        changed = true;
      }
      if (e.target === oldId) {
        updated.target = newId;
        changed = true;
      }
      return changed ? updated : e;
    });
    this.moduleSpecs = this.moduleSpecs.map((s) => (s.id === oldId ? { ...s, id: newId } : s));
    this.connectionSpecs = this.connectionSpecs.map((c) => {
      const updated = { ...c };
      let changed = false;
      if (c.source === oldId) {
        updated.source = newId;
        changed = true;
      }
      if (c.target === oldId) {
        updated.target = newId;
        changed = true;
      }
      return changed ? updated : c;
    });
  }

  pruneExternalRemovals(removedModuleIds: Set<string>, removedConnKeys: Set<string>): boolean {
    // Both endpoints of saved edges matter: undo must not re-create an edge
    // pointing at an externally-removed neighbor.
    if (this.pastedNodes.some((n) => removedModuleIds.has(n.id))) return false;
    if (
      this.pastedEdges.some((e) => removedModuleIds.has(e.source) || removedModuleIds.has(e.target))
    )
      return false;
    // Drop pasted edges whose connection was removed externally (endpoints
    // surviving), so redo cannot resurrect the deleted connection.
    this.pastedEdges = this.pastedEdges.filter(
      (e) => !removedConnKeys.has(connKey(e.source, e.sourceHandle, e.target, e.targetHandle)),
    );
    this.connectionSpecs = this.connectionSpecs.filter(
      (c) => !removedConnKeys.has(connKey(c.source, c.source_handle, c.target, c.target_handle)),
    );
    return true;
  }
}

// ── UpdateConfigCommand ──

export class UpdateConfigCommand implements Command {
  readonly label = "Update Config";

  constructor(
    public nodeId: string,
    public readonly key: string,
    public readonly oldValue: unknown,
    public newValue: unknown,
    public readonly oldConfigs: Record<string, unknown>,
    public newConfigs: Record<string, unknown>,
  ) {}

  async execute(editor: EditorState) {
    const node = editor.nodes.find((n) => n.id === this.nodeId);
    if (node) {
      editor.props.svelteFlow.updateNodeData(this.nodeId, {
        ...node.data,
        configs: this.newConfigs,
      });
    }
    // Only the edited key goes to the backend — the full configs snapshot may
    // contain display-only values that must not enter the persisted spec.
    await setModuleConfigs(this.nodeId, { [this.key]: this.newValue });
  }

  async undo(editor: EditorState) {
    const node = editor.nodes.find((n) => n.id === this.nodeId);
    if (node) {
      editor.props.svelteFlow.updateNodeData(this.nodeId, {
        ...node.data,
        configs: this.oldConfigs,
      });
    }
    await setModuleConfigs(this.nodeId, { [this.key]: this.oldValue });
  }

  remapId(oldId: string, newId: string) {
    if (this.nodeId === oldId) this.nodeId = newId;
  }

  pruneExternalRemovals(removedModuleIds: Set<string>): boolean {
    return !removedModuleIds.has(this.nodeId);
  }
}

// ── UpdateTitleCommand ──

export class UpdateTitleCommand implements Command {
  readonly label = "Update Title";

  constructor(
    private nodeId: string,
    private oldTitle: string | null,
    private newTitle: string | null,
  ) {}

  async execute(editor: EditorState) {
    editor.props.svelteFlow.updateNodeData(this.nodeId, { title: this.newTitle });
  }

  async undo(editor: EditorState) {
    editor.props.svelteFlow.updateNodeData(this.nodeId, { title: this.oldTitle });
  }

  remapId(oldId: string, newId: string) {
    if (this.nodeId === oldId) this.nodeId = newId;
  }

  pruneExternalRemovals(removedModuleIds: Set<string>): boolean {
    return !removedModuleIds.has(this.nodeId);
  }
}

// ── UpdateExtensionCommand ──

export class UpdateExtensionCommand implements Command {
  readonly label = "Update Extension";

  constructor(
    public nodeId: string,
    public readonly key: string,
    public readonly oldValue: any,
    public newValue: any,
  ) {}

  async execute(editor: EditorState) {
    editor.props.svelteFlow.updateNodeData(this.nodeId, { [this.key]: this.newValue ?? undefined });
    await updateModuleSpec(this.nodeId, { [this.key]: this.newValue ?? null });
    if (this.key === "port_colors") editor.refreshEdgeColorsForNode(this.nodeId, this.newValue);
  }

  async undo(editor: EditorState) {
    editor.props.svelteFlow.updateNodeData(this.nodeId, { [this.key]: this.oldValue ?? undefined });
    await updateModuleSpec(this.nodeId, { [this.key]: this.oldValue ?? null });
    if (this.key === "port_colors") editor.refreshEdgeColorsForNode(this.nodeId, this.oldValue);
  }

  remapId(oldId: string, newId: string) {
    if (this.nodeId === oldId) this.nodeId = newId;
  }

  pruneExternalRemovals(removedModuleIds: Set<string>): boolean {
    return !removedModuleIds.has(this.nodeId);
  }
}

// ── BatchUpdateExtensionCommand ──

type ExtDelta = { id: string; oldValue: any; newValue: any };

export class BatchUpdateExtensionCommand implements Command {
  readonly label = "Update Extension";

  constructor(
    private deltas: ExtDelta[],
    private key: string,
  ) {}

  async execute(editor: EditorState) {
    for (const d of this.deltas) {
      editor.props.svelteFlow.updateNodeData(d.id, { [this.key]: d.newValue ?? undefined });
      await updateModuleSpec(d.id, { [this.key]: d.newValue ?? null });
      if (this.key === "port_colors") editor.refreshEdgeColorsForNode(d.id, d.newValue);
    }
  }

  async undo(editor: EditorState) {
    for (const d of this.deltas) {
      editor.props.svelteFlow.updateNodeData(d.id, { [this.key]: d.oldValue ?? undefined });
      await updateModuleSpec(d.id, { [this.key]: d.oldValue ?? null });
      if (this.key === "port_colors") editor.refreshEdgeColorsForNode(d.id, d.oldValue);
    }
  }

  remapId(oldId: string, newId: string) {
    this.deltas = this.deltas.map((d) => (d.id === oldId ? { ...d, id: newId } : d));
  }

  pruneExternalRemovals(removedModuleIds: Set<string>): boolean {
    this.deltas = this.deltas.filter((d) => !removedModuleIds.has(d.id));
    return this.deltas.length > 0;
  }
}

// ── ToggleDisabledCommand ──

type DisabledDelta = { id: string; wasDisabled: boolean };

export class ToggleDisabledCommand implements Command {
  readonly label: string;

  constructor(
    private deltas: DisabledDelta[],
    private setDisabled: boolean,
  ) {
    this.label = setDisabled ? "Disable" : "Enable";
  }

  async execute(editor: EditorState) {
    for (const d of this.deltas) {
      editor.props.svelteFlow.updateNodeData(d.id, { disabled: this.setDisabled });
      await updateModuleSpec(d.id, { disabled: this.setDisabled });
      if (editor.running) {
        if (this.setDisabled) {
          await stopModule(d.id).catch(() => {});
        } else {
          await startModule(d.id).catch(() => {});
        }
      }
    }
  }

  async undo(editor: EditorState) {
    for (const d of this.deltas) {
      editor.props.svelteFlow.updateNodeData(d.id, { disabled: d.wasDisabled });
      await updateModuleSpec(d.id, { disabled: d.wasDisabled });
      if (editor.running) {
        if (d.wasDisabled) {
          await stopModule(d.id).catch(() => {});
        } else {
          await startModule(d.id).catch(() => {});
        }
      }
    }
  }

  remapId(oldId: string, newId: string) {
    this.deltas = this.deltas.map((d) => (d.id === oldId ? { ...d, id: newId } : d));
  }

  pruneExternalRemovals(removedModuleIds: Set<string>): boolean {
    this.deltas = this.deltas.filter((d) => !removedModuleIds.has(d.id));
    return this.deltas.length > 0;
  }
}

// ── ToggleShowErrCommand ──

type ShowErrDelta = { id: string; wasShowErr: boolean };

async function setShowErr(editor: EditorState, id: string, showErr: boolean) {
  editor.props.svelteFlow.updateNodeData(id, { show_err: showErr });
  // null removes the key, so specs only carry show_err where it is on
  await updateModuleSpec(id, { show_err: showErr || null });
}

export class ToggleShowErrCommand implements Command {
  readonly label = "Toggle Error Display";

  constructor(private deltas: ShowErrDelta[]) {}

  async execute(editor: EditorState) {
    for (const d of this.deltas) {
      await setShowErr(editor, d.id, !d.wasShowErr);
    }
  }

  async undo(editor: EditorState) {
    for (const d of this.deltas) {
      await setShowErr(editor, d.id, d.wasShowErr);
    }
  }

  remapId(oldId: string, newId: string) {
    this.deltas = this.deltas.map((d) => (d.id === oldId ? { ...d, id: newId } : d));
  }

  pruneExternalRemovals(removedModuleIds: Set<string>): boolean {
    this.deltas = this.deltas.filter((d) => !removedModuleIds.has(d.id));
    return this.deltas.length > 0;
  }
}

// --- History cache (per patch ID) ---

const historyCache = new Map<string, CommandHistory>();

export function getOrCreateHistory(patchId: string, maxLength: number): CommandHistory {
  let h = historyCache.get(patchId);
  if (!h) {
    h = new CommandHistory(maxLength);
    historyCache.set(patchId, h);
  }
  return h;
}

export function markHistorySaved(patchId: string): void {
  historyCache.get(patchId)?.markSaved();
}

export function removeHistory(patchId: string): void {
  historyCache.delete(patchId);
}
