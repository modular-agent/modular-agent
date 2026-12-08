<script lang="ts">
  import { fade } from "svelte/transition";

  import {
    Background,
    BackgroundVariant,
    ControlButton,
    Controls,
    MiniMap,
    Panel,
    SvelteFlow,
    type Connection,
    type NodeEventWithPointer,
    type NodeTargetEventWithPointer,
    type EdgeTypes,
    type NodeTypes,
    type OnMove,
  } from "@xyflow/svelte";
  import { getPatchSpec } from "tauri-plugin-modular-agent-api";

  import { goto } from "$app/navigation";

  import CustomBezierEdge from "$lib/components/connection/custom-bezier-edge.svelte";
  import CustomConnectionLine from "$lib/components/connection/custom-connection-line.svelte";
  import { ModuleList } from "$lib/components/module-list/index.js";
  import PatchActionDialog from "$lib/components/patch-action-dialog.svelte";
  import { settingsDialog } from "$lib/components/settings/state.svelte";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import * as Dialog from "$lib/components/ui/dialog/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { coreSettingsStore } from "$lib/core-settings-store.svelte";
  import { isFrameNode } from "$lib/frames";
  import {
    getHotkeyKey,
    matchHotkey,
    isSequence,
    getSequenceFirst,
    getSequenceSecond,
    matchFirstChord,
    type ResolvedHotkeys,
  } from "$lib/hotkeys";
  import { getEdgeColor, getModuleDefinitions, resolveColorCss, saveAsPatch } from "$lib/module";
  import { tabStore } from "$lib/tab-store.svelte";
  import type { CanvasNode, PatchEdge } from "$lib/types";

  import { useEditor } from "./context.svelte";
  import FrameNode from "./frame-node.svelte";
  import ModuleNode from "./module-node.svelte";
  import NodeContextMenu from "./node-context-menu.svelte";
  import PaneContextMenu from "./pane-context-menu.svelte";
  import { compatiblePorts, portMode } from "./port-modes";

  const editor = useEditor();
  function validPortConnection(connection: {
    source: string;
    target: string;
    sourceHandle?: string | null;
    targetHandle?: string | null;
  }) {
    const defs = getModuleDefinitions();
    const source = editor.nodes.find((n) => n.id === connection.source);
    const target = editor.nodes.find((n) => n.id === connection.target);
    return compatiblePorts(
      portMode(source ? defs[source.data.def_name] : null, "output", connection.sourceHandle ?? ""),
      portMode(target ? defs[target.data.def_name] : null, "input", connection.targetHandle ?? ""),
    );
  }

  // --- Hotkey resolution ---

  const hotkeys: ResolvedHotkeys = $derived(coreSettingsStore.hotkeys);
  const quickAddModules = $derived(coreSettingsStore.quickAddModules);

  const nodeTypes: NodeTypes = {
    module: ModuleNode,
    frame: FrameNode,
  };

  // Stopped draws a blueprint grid; running leaves the board plain.
  const board = $derived(
    editor.running
      ? { line: undefined, variant: undefined }
      : { line: "var(--color-board-blueprint-line)", variant: BackgroundVariant.Lines },
  );

  const edgeTypes: EdgeTypes = {
    default: CustomBezierEdge,
  };

  // --- MiniMap visibility ---

  let showMiniMap = $state(false);
  let canvasContainer: HTMLElement;
  const HIDE_MARGIN = 50;

  function updateMiniMapVisibility() {
    const nodes = editor.nodes;
    if (nodes.length === 0) {
      showMiniMap = false;
      return;
    }

    const container = canvasContainer?.querySelector(".svelte-flow");
    if (!container) return;

    const w = container.clientWidth;
    const h = container.clientHeight;
    const bounds = editor.props.svelteFlow.getNodesBounds(nodes);
    const vp = editor.props.svelteFlow.getViewport();

    const sL = bounds.x * vp.zoom + vp.x;
    const sT = bounds.y * vp.zoom + vp.y;
    const sR = (bounds.x + bounds.width) * vp.zoom + vp.x;
    const sB = (bounds.y + bounds.height) * vp.zoom + vp.y;

    const isOutside = sL < 0 || sT < 0 || sR > w || sB > h;
    const isWellInside =
      sL > HIDE_MARGIN && sT > HIDE_MARGIN && sR < w - HIDE_MARGIN && sB < h - HIDE_MARGIN;

    if (isOutside) showMiniMap = true;
    else if (isWellInside) showMiniMap = false;
  }

  $effect(() => {
    editor.nodes;
    updateMiniMapVisibility();
  });

  // --- Mouse position tracking ---

  let mouseX = $state(0);
  let mouseY = $state(0);

  function handleMouseMove(event: MouseEvent) {
    if (!editor.active) return;
    mouseX = event.clientX;
    mouseY = event.clientY;
  }

  // --- Keyboard shortcuts ---

  function isEditableElement(el: EventTarget | null): boolean {
    return (
      el instanceof HTMLInputElement ||
      el instanceof HTMLTextAreaElement ||
      (el instanceof HTMLElement && el.isContentEditable)
    );
  }

  function handleKeyup(event: KeyboardEvent) {
    if (event.key === "Alt") editor.modifierPressed = false;
  }

  function handleWindowBlur() {
    editor.modifierPressed = false;
  }

  // Key sequence state
  let pendingSequence: { firstChord: string; timestamp: number } | null = $state(null);
  const SEQUENCE_TIMEOUT = 500;

  // Quick Add debounce
  let lastQuickAddTime = 0;
  const QUICK_ADD_DEBOUNCE = 200;

  // Action table: id → { handler, skipEditable, preventDefault }
  type ActionEntry = {
    id: string;
    handler: () => void;
    skipEditable?: boolean;
    preventDefault?: boolean;
    /** Allow Ctrl+C to pass through when text is selected */
    passThroughOnSelection?: boolean;
  };

  const actions: ActionEntry[] = [
    {
      id: "editor.save",
      handler: () => editor.savePatch(),
      preventDefault: true,
    },
    {
      id: "editor.toggle_run",
      handler: () => {
        if (editor.running) editor.stopPatch();
        else editor.startPatch();
      },
      preventDefault: true,
    },
    {
      id: "editor.cut",
      handler: () => editor.cutNodesAndEdges(),
      skipEditable: true,
    },
    {
      id: "editor.copy",
      handler: () => editor.copyNodesAndEdges(),
      skipEditable: true,
      passThroughOnSelection: true,
    },
    {
      id: "editor.paste",
      handler: () => editor.pasteNodesAndEdges(canvasContainer.getBoundingClientRect()),
      skipEditable: true,
    },
    {
      id: "editor.select_all",
      handler: () => editor.selectAllNodesAndEdges(),
      skipEditable: true,
      preventDefault: true,
    },
    {
      id: "editor.add_module",
      handler: () => editor.showModuleList(mouseX, mouseY),
      skipEditable: true,
      preventDefault: true,
    },
    {
      id: "editor.undo",
      handler: () => {
        if (!editor.history.executing) editor.undo();
      },
      skipEditable: true,
      preventDefault: true,
    },
    {
      id: "editor.redo",
      handler: () => {
        if (!editor.history.executing) editor.redo();
      },
      skipEditable: true,
      preventDefault: true,
    },
    {
      id: "editor.toggle_sidebar",
      handler: () => editor.toggleSidebar(),
      skipEditable: true,
      preventDefault: true,
    },
    // Quick Add entries are handled separately
  ];

  // Build quick add action entries from resolved hotkeys
  const quickAddIds = $derived([...quickAddModules.keys()]);

  function handleKeydown(event: KeyboardEvent) {
    if (!editor.active) return;
    // Skip if already handled by +layout.svelte (e.g. fullscreen toggle)
    if (event.defaultPrevented) return;

    // Escape: close popups (hardcoded)
    if (event.key === "Escape") {
      // During IME composition Escape only cancels the conversion.
      if (event.isComposing) return;
      if (editor.openModuleList) {
        editor.hideModuleList();
        return;
      }
      return;
    }

    // Alt: snap modifier (hardcoded)
    if (event.key === "Alt") {
      editor.modifierPressed = true;
      return;
    }

    // Ctrl+R: prevent browser refresh (hardcoded)
    if (event.key === "r" && (event.ctrlKey || event.metaKey)) {
      event.preventDefault();
      return;
    }

    // This handler listens on the window, so keys pressed in the settings
    // dialog would otherwise act on the canvas behind it.
    if (settingsDialog.open) return;

    const editable = isEditableElement(event.target);

    // Delete/Backspace: delete selected nodes/edges.
    // Placed here (not in the hotkey table) because event.preventDefault() must fire at the
    // window level to suppress macOS WKWebView's back-navigation default for Backspace.
    // This replaces SvelteFlow's built-in deleteKey behavior (removed from SvelteFlow props).
    if (event.key === "Delete" || event.key === "Backspace") {
      if (!editable) {
        event.preventDefault();
        editor.deleteSelectedNodesAndEdges();
      }
      return;
    }

    const now = Date.now();

    // --- Sequence handling ---
    const pending = pendingSequence;
    if (pending) {
      const elapsed = now - pending.timestamp;
      if (elapsed < SEQUENCE_TIMEOUT) {
        // Check all hotkeys for a sequence whose first chord matches pending
        for (const h of hotkeys) {
          if (!isSequence(h.key)) continue;
          if (getSequenceFirst(h.key) !== pending.firstChord) continue;
          // Match the second chord
          const secondChord = getSequenceSecond(h.key);
          if (!matchHotkey(event, secondChord)) continue;

          // Found a sequence match
          pendingSequence = null;

          // Find action or quick add
          const action = actions.find((a) => a.id === h.id);
          if (action) {
            if (action.skipEditable && editable) return;
            if (action.preventDefault) event.preventDefault();
            action.handler();
            return;
          }
          if (quickAddIds.includes(h.id)) {
            if (editable) return;
            handleQuickAdd(h.id, now);
            event.preventDefault();
            return;
          }
        }
      }
      // Timeout or no match — reset
      pendingSequence = null;
    }

    // --- Check if any sequence starts with this keypress ---
    let sequenceCandidate = false;
    for (const h of hotkeys) {
      if (!isSequence(h.key)) continue;
      if (matchFirstChord(event, getSequenceFirst(h.key))) {
        sequenceCandidate = true;
        break;
      }
    }

    if (sequenceCandidate) {
      // Build chord string for pending state
      const parts: string[] = [];
      if (event.ctrlKey) parts.push("ctrl");
      if (event.metaKey) parts.push("meta");
      if (event.shiftKey) parts.push("shift");
      parts.push(event.key.toLowerCase());
      pendingSequence = { firstChord: parts.join("+"), timestamp: now };
      event.preventDefault();
      return;
    }

    // --- Single-chord matching ---

    // Check standard actions
    for (const action of actions) {
      const key = getHotkeyKey(hotkeys, action.id);
      if (!key || isSequence(key)) continue;
      if (!matchHotkey(event, key)) continue;

      if (action.skipEditable && editable) return;

      // Special: Ctrl+C pass-through when text is selected
      if (action.passThroughOnSelection) {
        const selection = window.getSelection();
        if (selection && !selection.isCollapsed) return;
      }

      if (action.preventDefault) event.preventDefault();
      action.handler();
      return;
    }

    // Check quick add actions
    for (const qaId of quickAddIds) {
      const key = getHotkeyKey(hotkeys, qaId);
      if (!key || isSequence(key)) continue;
      if (!matchHotkey(event, key)) continue;
      if (editable) return;
      handleQuickAdd(qaId, now);
      event.preventDefault();
      return;
    }
  }

  function handleQuickAdd(actionId: string, now: number) {
    if (now - lastQuickAddTime < QUICK_ADD_DEBOUNCE) return;
    lastQuickAddTime = now;
    const moduleName = quickAddModules.get(actionId);
    if (moduleName) {
      editor.addModule(moduleName, { x: mouseX, y: mouseY });
    }
  }

  // --- Module list popup ---

  let moduleListRef: HTMLDivElement | null = $state(null);

  function handlePaneDblClick(event: MouseEvent) {
    const target = event.target as HTMLElement;
    if (
      target.closest(".svelte-flow__node") ||
      target.closest(".svelte-flow__controls") ||
      target.closest(".svelte-flow__minimap") ||
      target.closest(".svelte-flow__edge")
    )
      return;
    editor.showModuleList(event.clientX, event.clientY);
  }

  async function handleAddModuleFromPopup(name: string) {
    await editor.addModule(name, { x: editor.moduleListOriginX, y: editor.moduleListOriginY });
    editor.hideModuleList();
  }

  function handleWindowMouseDown(event: MouseEvent) {
    if (!editor.active) return;
    if (editor.openModuleList && !moduleListRef?.contains(event.target as Node)) {
      editor.hideModuleList();
    }
  }

  // --- Canvas event handlers ---

  function handleBeforeConnect(connection: Connection): PatchEdge {
    const srcNode = editor.nodes.find((n) => n.id === connection.source);
    const portColors = srcNode?.data.port_colors;
    let color: string | null = null;
    if (portColors && connection.sourceHandle && connection.sourceHandle !== "err") {
      color = resolveColorCss(portColors[connection.sourceHandle]);
    }
    if (!color) color = getEdgeColor(connection.sourceHandle);
    return {
      id: crypto.randomUUID(),
      ...connection,
      ...(color ? { style: `stroke: ${color};` } : {}),
    };
  }

  async function handleOnConnect(connection: Connection) {
    await editor.handleOnConnect(connection);
  }

  const handleNodeContextMenu: NodeEventWithPointer<MouseEvent, CanvasNode> = ({ event, node }) => {
    event.preventDefault();
    if (editor.readonly) return;
    // The node menu is about modules. A frame's header gets the menu its
    // area gets, which is the pane's.
    if (isFrameNode(node)) {
      editor.showPaneContextMenu(event.clientX, event.clientY);
      return;
    }

    const [selectedNodes] = editor.selectedNodesAndEdges();
    if (!selectedNodes.some((n) => n.id === node.id)) {
      editor.nodes.forEach((n) => {
        editor.props.svelteFlow.updateNode(n.id, { selected: false });
      });
      editor.props.svelteFlow.updateNode(node.id, { selected: true });
    }

    editor.showNodeContextMenu(event.clientX, event.clientY);
  };

  function handleSelectionContextMenu({ event }: { event: MouseEvent }) {
    event.preventDefault();
    editor.showNodeContextMenu(event.clientX, event.clientY);
  }

  function handleNodeClick() {
    editor.hideNodeContextMenu();
    editor.hideModuleList();
  }

  // The node drag events also fire for a drag of the selection overlay (with
  // targetNode null) and carry every dragged node either way, so they are the
  // only drag events handled. onselectiondragstop does not fire when one node
  // of a selection is dragged.
  function handleNodeDragStart({ nodes }: { nodes: CanvasNode[] }) {
    editor.handleNodeDragStart(nodes);
  }

  const handleNodeDragStop: NodeTargetEventWithPointer<
    MouseEvent | TouchEvent,
    CanvasNode
  > = async ({ nodes }) => {
    await editor.handleNodeDragStop(nodes);
    updateMiniMapVisibility();
  };

  const handleOnMoveEnd: OnMove = async (_event, viewport) => {
    await editor.handleOnMoveEnd(viewport);
    updateMiniMapVisibility();
  };

  function handleSelectionClick() {
    editor.hideNodeContextMenu();
  }

  function handlePaneClick() {
    editor.hideNodeContextMenu();
    editor.hidePaneContextMenu();
    editor.hideModuleList();
  }

  // Deleting goes through handleKeydown only. SvelteFlow's own delete would
  // take a frame's modules with the frame. (`deleteKey={null}` is not the way
  // to turn it off: its key handler then logs a warning on every key event.)
  async function refuseBuiltInDelete() {
    return false;
  }

  function handlePaneContextMenu({ event }: { event: MouseEvent }) {
    event.preventDefault();
    editor.showPaneContextMenu(event.clientX, event.clientY);
  }

  async function handleSaveAsSubmit() {
    editor.openSaveAsDialog = false;
    if (!editor.saveAsName) return;
    if (editor.saveAsName === editor.name) {
      await editor.savePatch();
      return;
    }
    const s = await getPatchSpec(editor.patch_id);
    if (!s) return;
    const new_id = await saveAsPatch(editor.saveAsName, s);
    if (!new_id) return;
    tabStore.openTab(new_id, editor.saveAsName);
    goto(`/patch_editor/${new_id}`, { noScroll: true });
  }
</script>

<svelte:window
  onkeydown={handleKeydown}
  onkeyup={handleKeyup}
  onblur={handleWindowBlur}
  onmousedown={handleWindowMouseDown}
  onmousemove={handleMouseMove}
/>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  bind:this={canvasContainer}
  class="flex-1 w-full"
  style="--connection-opacity: {editor.connectionOpacity};"
  ondblclick={handlePaneDblClick}
>
  <SvelteFlow
    id={editor.patch_id}
    attributionPosition="bottom-right"
    class="flex-1 w-full"
    colorMode={(coreSettingsStore.colorMode as "light" | "dark" | "system") || "system"}
    connectionLineComponent={CustomConnectionLine}
    connectionRadius={38}
    disableKeyboardA11y
    {edgeTypes}
    bind:edges={editor.edges}
    initialViewport={editor.props.flow().viewport ?? { x: 0, y: 0, zoom: 1 }}
    maxZoom={2}
    minZoom={0.1}
    bind:nodes={editor.nodes}
    {nodeTypes}
    nodesDraggable={!editor.readonly}
    nodesConnectable={!editor.readonly}
    elementsSelectable={!editor.readonly}
    onbeforedelete={refuseBuiltInDelete}
    onbeforeconnect={handleBeforeConnect}
    isValidConnection={validPortConnection}
    onconnect={handleOnConnect}
    onnodeclick={handleNodeClick}
    onnodedragstart={handleNodeDragStart}
    onnodedragstop={handleNodeDragStop}
    onnodecontextmenu={handleNodeContextMenu}
    onmoveend={handleOnMoveEnd}
    onpaneclick={handlePaneClick}
    onpanecontextmenu={handlePaneContextMenu}
    onselectionclick={handleSelectionClick}
    onselectioncontextmenu={handleSelectionContextMenu}
    snapGrid={editor.effectiveSnapGrid}
    zoomOnDoubleClick={false}
  >
    <Background
      bgColor="var(--color-board-background)"
      gap={editor.gridGap}
      lineWidth={1}
      variant={board.variant}
      patternColor={board.line}
    />

    {#if editor.readonly}
      <Panel position="top-left">
        <Badge
          variant="secondary"
          title="A frame shows an instance. Only the primary instance of every frame can be edited."
        >
          Read-only
        </Badge>
      </Panel>
    {/if}

    <Controls>
      {#snippet before()}
        <ControlButton
          onclick={() => editor.toggleSnap()}
          title="Snap (Alt)"
          class={editor.snapEnabled ? undefined : "icon-slashed"}
        >
          <img
            src="data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHdpZHRoPSIxNiIgaGVpZ2h0PSIxNiIgdmlld0JveD0iMCAwIDI0IDI0IiBmaWxsPSJub25lIiBzdHJva2U9IiNmZmZmZmYiIHN0cm9rZS13aWR0aD0iMiIgc3Ryb2tlLWxpbmVjYXA9InJvdW5kIiBzdHJva2UtbGluZWpvaW49InJvdW5kIiBjbGFzcz0ibHVjaWRlIGx1Y2lkZS1tYWduZXQtaWNvbiBsdWNpZGUtbWFnbmV0Ij48cGF0aCBkPSJtMTIgMTUgNCA0Ii8+PHBhdGggZD0iTTIuMzUyIDEwLjY0OGExLjIwNSAxLjIwNSAwIDAgMCAwIDEuNzA0bDIuMjk2IDIuMjk2YTEuMjA1IDEuMjA1IDAgMCAwIDEuNzA0IDBsNi4wMjktNi4wMjlhMSAxIDAgMSAxIDMgM2wtNi4wMjkgNi4wMjlhMS4yMDUgMS4yMDUgMCAwIDAgMCAxLjcwNGwyLjI5NiAyLjI5NmExLjIwNSAxLjIwNSAwIDAgMCAxLjcwNCAwbDYuMzY1LTYuMzY3QTEgMSAwIDAgMCA4LjcxNiA0LjI4MnoiLz48cGF0aCBkPSJtNSA4IDQgNCIvPjwvc3ZnPg=="
            alt="snap"
          />
        </ControlButton>
      {/snippet}
    </Controls>
    {#if showMiniMap}
      <div transition:fade={{ duration: 150 }}>
        <MiniMap />
      </div>
    {/if}

    <NodeContextMenu
      bind:open={editor.openNodeContextMenu}
      x={editor.nodeContextMenuX}
      y={editor.nodeContextMenuY}
      selectedCount={editor.selectedCount}
      {hotkeys}
      onenable={() => editor.enable()}
      ondisable={() => editor.disable()}
      oncut={() => editor.cutNodesAndEdges()}
      oncopy={() => editor.copyNodesAndEdges()}
      onexport={() => editor.exportSelected()}
      ontoggleerr={() => editor.toggleErr()}
      oncolor={(c) => editor.setSelectedNodesColor(c)}
      onapplycolortoports={() => editor.applyColorToPorts()}
      onclearportcolors={() => editor.clearPortColors()}
      onalign={(d) => editor.alignNodes(d)}
      ondistribute={(d) => editor.distributeNodes(d)}
    />

    <PaneContextMenu
      bind:open={editor.openPaneContextMenu}
      x={editor.paneContextMenuX}
      y={editor.paneContextMenuY}
      running={editor.running}
      snapEnabled={editor.snapEnabled}
      {hotkeys}
      onstart={() => editor.startPatch()}
      onstop={() => editor.stopPatch()}
      onnew={() => editor.showNewPatchDialog()}
      onsave={() => editor.savePatch()}
      onsaveas={() => editor.showSaveAsDialog()}
      onimport={() => editor.importPatchAndNavigate()}
      onexport={() => editor.exportPatch()}
      canUndo={editor.history.canUndo}
      canRedo={editor.history.canRedo}
      onundo={() => editor.undo()}
      onredo={() => editor.redo()}
      onpaste={() =>
        editor.pasteNodesAndEdges(canvasContainer.getBoundingClientRect(), {
          x: editor.paneContextMenuX,
          y: editor.paneContextMenuY,
        })}
      onaddmodule={() => editor.showModuleList(mouseX, mouseY)}
      onaddframe={() => editor.addFrame({ x: editor.paneContextMenuX, y: editor.paneContextMenuY })}
      oncopyframeid={editor.paneContextMenuFrame === null
        ? undefined
        : () => editor.copyFrameId(editor.paneContextMenuFrame!)}
      ondeleteframe={editor.paneContextMenuFrame === null
        ? undefined
        : () => editor.deleteFrame(editor.paneContextMenuFrame!)}
      ontogglesnap={() => editor.toggleSnap()}
    />
  </SvelteFlow>
</div>

<div
  bind:this={moduleListRef}
  class="fixed z-50 w-64 rounded-md border shadow-lg bg-popover text-popover-foreground"
  class:hidden={!editor.openModuleList}
  style="left: {editor.moduleListX}px; top: {editor.moduleListY}px;"
>
  <ModuleList onAddModule={handleAddModuleFromPopup} visible={editor.openModuleList} />
</div>

<PatchActionDialog
  action="New"
  name={editor.name}
  onAction={(name) => editor.newPatchAndNavigate(name)}
  bind:open={editor.openNewPatchDialog}
/>

<Dialog.Root bind:open={editor.openSaveAsDialog}>
  <Dialog.Content class="sm:max-w-[425px]">
    <form
      onsubmit={(e) => {
        e.preventDefault();
        handleSaveAsSubmit();
      }}
    >
      <Dialog.Header>
        <Dialog.Title>Save As...</Dialog.Title>
      </Dialog.Header>
      <div class="mt-4 mb-4">
        <Input id="save-as-name" name="name" bind:value={editor.saveAsName} />
      </div>
      <Dialog.Footer>
        <Button type="submit">Save</Button>
      </Dialog.Footer>
    </form>
  </Dialog.Content>
</Dialog.Root>

<style>
  :root {
    --resize-control-size: 2px;
    --resize-control-color: var(--color-ring);
  }
  :global(.svelte-flow .svelte-flow__edges) {
    z-index: 1001;
    pointer-events: none;
  }
  :global(.svelte-flow__edge .svelte-flow__edge-path) {
    stroke-width: 8px;
    stroke-opacity: var(--connection-opacity, 1);
  }
  :global(.svelte-flow__edge.selected .svelte-flow__edge-path) {
    stroke-opacity: 1;
  }
  :global(.svelte-flow__connection-path) {
    stroke-opacity: var(--connection-opacity, 1);
  }
  :global(.svelte-flow__resize-control.handle) {
    border: calc(var(--resize-control-size) * 1.5) solid var(--resize-control-color);
    border-radius: var(--resize-control-size);
    width: 0px;
    height: 0px;
  }
  :global(.svelte-flow__resize-control.line.top) {
    border-top: var(--resize-control-size) solid var(--resize-control-color);
  }
  :global(.svelte-flow__resize-control.line.right) {
    border-right: var(--resize-control-size) solid var(--resize-control-color);
  }
  :global(.svelte-flow__resize-control.line.bottom) {
    border-bottom: var(--resize-control-size) solid var(--resize-control-color);
  }
  :global(.svelte-flow__resize-control.line.left) {
    border-left: var(--resize-control-size) solid var(--resize-control-color);
  }
  :global(.svelte-flow__controls) {
    margin-left: 8px;
    margin-bottom: 8px;
  }
  :global(.svelte-flow__minimap) {
    margin-right: 8px;
    margin-bottom: 8px;
  }
  :global(.svelte-flow__attribution) {
    z-index: 20;
  }
  :global(.svelte-flow__controls-button svg.size-4) {
    max-width: 16px;
    max-height: 16px;
  }
  :global(.svelte-flow__controls-button.icon-slashed) {
    position: relative;
    opacity: 0.5;
  }
  :global(.svelte-flow__controls-button.icon-slashed::after) {
    content: "";
    position: absolute;
    top: 50%;
    left: 50%;
    width: 80%;
    height: 0;
    border-top: 1.5px solid currentColor;
    transform: translate(-50%, -50%) rotate(-45deg);
    pointer-events: none;
  }
</style>
