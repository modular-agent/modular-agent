<script lang="ts" module>
  const bgColors = [
    "bg-muted dark:bg-muted",
    "bg-module-background dark:bg-module-background",
    "bg-destructive dark:bg-destructive",
  ];

  const highlightColor = "var(--color-module-highlight)";

  const DEFAULT_HANDLE_STYLE = "width: 10px; height: 10px;";

  const HANDLE_INSET = 20;
  const HANDLE_OFFSET = 73;
  const HANDLE_OFFSET_NO_TITLE = 32;
  const HANDLE_GAP = 25.5;
  const DEFAULT_MAX_NODE_HEIGHT = 500;
  const DEFAULT_MAX_NODE_WIDTH = 500;

  // A per-instance node lies on a larger card. How far the card reaches past
  // the node, and its radius, as fractions of the snap grid, which sizes the
  // nodes. The radius is less than the reach: the cards of two nodes that touch
  // then overlap along straight edges, and their outline has no dent where they
  // meet.
  const CARD_OUTSET = 28 / 240;
  const CARD_RADIUS = 24 / 240;
</script>

<script lang="ts">
  import { onDestroy } from "svelte";
  import type { Snippet } from "svelte";
  import { Spring } from "svelte/motion";

  import {
    Handle,
    NodeResizer,
    Position,
    useUpdateNodeInternals,
    ViewportPortal,
  } from "@xyflow/svelte";
  import type { NodeProps, ResizeDragEvent, ResizeParams } from "@xyflow/svelte";
  import { type ModuleDefinition, type ModuleSpec } from "tauri-plugin-modular-agent-api";

  import { ScrollArea } from "$lib/components/ui/scroll-area/index.js";
  import {
    getEdgeColor,
    resolveColorCss,
    resolveNodeBgColor,
    resolveNodeFgColor,
  } from "$lib/module";

  import { useEditor } from "./context.svelte";
  import { getNodeStyle } from "./custom-ui/registry";
  import { PORT_RING_GAP, PORT_RING_WIDTH, type PortKind } from "./instances";

  type Props = NodeProps & {
    data: ModuleSpec;
    moduleDef: ModuleDefinition | null;
    inputCount: number;
    portColors?: Record<string, number | string> | null;
    // The patch is running but this module is not (see module-node).
    halted?: boolean;
    title: Snippet;
    contents: Snippet;
  };

  let {
    id,
    data,
    moduleDef,
    selected,
    width,
    height,
    positionAbsoluteX,
    positionAbsoluteY,
    inputCount,
    portColors,
    halted = false,
    title,
    contents,
  }: Props = $props();

  function resolveHandleColor(portName: string): string | null {
    if (portName === "err") return getEdgeColor("err");
    if (portColors) {
      const c = resolveColorCss(portColors[portName]);
      if (c) return c;
    }
    return getEdgeColor(portName);
  }

  const editor = useEditor();

  function handleStyle(kind: PortKind, portName: string): string {
    const color = resolveHandleColor(portName) ?? "currentColor";
    let style = `${DEFAULT_HANDLE_STYLE} background-color: transparent; border: ${PORT_RING_WIDTH}px solid ${color};`;
    if (editor.isInstancePort(id, kind, portName)) {
      style += `outline: ${PORT_RING_WIDTH}px solid ${color}; outline-offset: ${PORT_RING_GAP}px;`;
    }
    return style;
  }

  const perInstance = $derived(editor.perInstanceIds.has(id));
  const cardOutset = $derived(editor.snapGridSize * CARD_OUTSET);

  const inputs = $derived(data.inputs ?? []);
  const outputs = $derived(data.outputs ?? []);
  const showErr = $derived(data.show_err ?? false);

  // Svelte Flow re-measures handles only on resize or type/position change, so an
  // err handle that appears on a mounted node would stay unknown and its edge undrawn.
  const updateNodeInternals = useUpdateNodeInternals();
  let measuredShowErr: boolean | undefined;
  $effect(() => {
    if (measuredShowErr !== undefined && showErr !== measuredShowErr) updateNodeInternals(id);
    measuredShowErr = showErr;
  });

  let hideTitle = $derived(moduleDef?.hide_title ?? false);
  const freeSize = $derived(moduleDef?.hints?.free_size === true);
  const noResize = $derived(moduleDef?.hints?.no_resize === true);
  let bgColor = $derived(bgColors[moduleDef ? (data.disabled ? 0 : 1) : 2]);
  // Custom background: disabled (bg-muted) and unknown-def (bg-destructive) keep their class
  const bgCustom = $derived(
    moduleDef && !data.disabled ? resolveNodeBgColor(data, moduleDef) : null,
  );
  const fgCustom = $derived(
    moduleDef && !data.disabled ? resolveNodeFgColor(data, moduleDef) : null,
  );
  const nodeStyle = $derived(getNodeStyle(data.def_name));

  let clientWidth = $state(0);
  let clientHeight = $state(0);
  let handleOffset = $derived(
    hideTitle
      ? clientHeight > 0 && clientHeight < HANDLE_OFFSET_NO_TITLE * 2
        ? clientHeight / 2 + 2
        : HANDLE_OFFSET_NO_TITLE
      : HANDLE_OFFSET,
  );

  let wd = $state<number | null>(null);
  let ht = $state<number | null>(null);
  let localResizing = false;

  // Sync from props when not resizing (for undo/redo, backend updates)
  $effect(() => {
    const w = width ?? null;
    const h = height ?? null;
    if (!localResizing) {
      wd = w;
      ht = h;
    }
  });

  function snapToGrid(value: number, gridSize: number): number {
    return Math.max(gridSize, Math.round(value / gridSize) * gridSize);
  }

  let resizeStartWidth: number | undefined;
  let resizeStartHeight: number | undefined;
  let clearResizeGuard: (() => void) | null = null;

  function onResizeStart() {
    localResizing = true;
    resizeStartWidth = width;
    resizeStartHeight = height;
    editor.resizing = true;
    // xyflow only calls onResizeEnd when a size change was detected. Guarantee the
    // flags reset if the user grabs a handle and releases without moving.
    // `clear` removes both listeners so the untriggered modality doesn't leak.
    const clear = () => {
      localResizing = false;
      editor.resizing = false;
      window.removeEventListener("mouseup", clear);
      window.removeEventListener("touchend", clear);
      clearResizeGuard = null;
    };
    clearResizeGuard = clear;
    window.addEventListener("mouseup", clear);
    window.addEventListener("touchend", clear);
  }

  // A node destroyed mid-resize (external merge, undo) never gets mouseup/touchend
  // handled here; release the listeners and the editor-wide resizing flag.
  onDestroy(() => clearResizeGuard?.());

  function onResize(_ev: ResizeDragEvent, params: ResizeParams) {
    if (editor.snapActive && !freeSize) {
      const g = editor.snapGridSize;
      wd = snapToGrid(params.width, g);
      ht = snapToGrid(params.height, g);
    } else {
      wd = params.width;
      ht = params.height;
    }
  }

  async function onResizeEnd(_ev: ResizeDragEvent, params: ResizeParams) {
    localResizing = false;
    editor.resizing = false;
    if (!data.id) return;
    let finalWidth = params.width;
    let finalHeight = params.height;
    if (editor.snapActive && !freeSize) {
      const g = editor.snapGridSize;
      finalWidth = snapToGrid(params.width, g);
      finalHeight = snapToGrid(params.height, g);
    }
    editor.props.svelteFlow.updateNode(data.id, { width: finalWidth, height: finalHeight });
    wd = finalWidth;
    ht = finalHeight;
    await editor.handleResizeEnd(
      data.id,
      resizeStartWidth,
      resizeStartHeight,
      finalWidth,
      finalHeight,
    );
  }

  let lastInputCount = $state(0);

  let highlight = new Spring(0, {
    stiffness: 0.03,
    damping: 1.0,
  });

  $effect(() => {
    if (inputCount > lastInputCount) {
      highlight.set(1, { instant: true });
      highlight.target = 0;
      lastInputCount = inputCount;
    }
  });
</script>

<NodeResizer
  isVisible={selected && !noResize && !editor.readonly}
  minWidth={freeSize ? 24 : undefined}
  minHeight={freeSize ? 24 : undefined}
  {onResizeStart}
  {onResize}
  {onResizeEnd}
/>
{#if perInstance}
  <!-- Under the nodes, not in this one: a selected node is raised over its neighbours. -->
  <ViewportPortal target="back">
    <div
      class="absolute pointer-events-none bg-module-background"
      style:left="{positionAbsoluteX - cardOutset}px"
      style:top="{positionAbsoluteY - cardOutset}px"
      style:width="{clientWidth + 2 * cardOutset}px"
      style:height="{clientHeight + 2 * cardOutset}px"
      style:border-radius="{editor.snapGridSize * CARD_RADIUS}px"
    ></div>
  </ViewportPortal>
{/if}
<div
  bind:clientWidth
  bind:clientHeight
  class="flex flex-col p-1"
  style:width={wd ? `${wd}px` : "auto"}
  style:max-width={wd ? undefined : `${DEFAULT_MAX_NODE_WIDTH}px`}
  style:height={ht ? `${ht}px` : "auto"}
  style:box-shadow={highlight.current > 0.05
    ? `0 0 ${highlight.current * 40}px ${highlightColor}`
    : ""}
>
  <div
    class="{bgCustom ? 'custom-bg' : bgColor} flex flex-col grow min-h-0 p-0 border-none rounded-xl"
    class:ring-2={halted}
    class:ring-destructive={halted}
    style:background-color={bgCustom
      ? (nodeStyle?.bodyBackground?.(bgCustom) ?? bgCustom)
      : undefined}
    style:color={fgCustom ?? undefined}
  >
    {#if hideTitle}
      {#if freeSize}
        <div class="w-full min-w-6 flex-none rounded-t-lg"></div>
      {:else}
        <div class="w-full min-w-40 flex-none rounded-t-lg"></div>
      {/if}
    {:else}
      <div
        class="w-full {freeSize ? 'min-w-6' : 'min-w-40'} flex-none pl-4 pr-4 pb-2 rounded-t-xl"
        style:background-color={bgCustom ?? undefined}
      >
        {@render title()}
      </div>
    {/if}
    <div class="w-full flex-none grid grid-cols-2 gap-1 mt-4 mb-2">
      <div>
        {#each inputs as input}
          {@const color = resolveHandleColor(input)}
          {#if input === "unit"}
            <div class="text-left text-[1.55rem] leading-none ml-6" style:color>▸</div>
          {:else}
            <div class="text-left ml-7" style:color>
              {input}
            </div>
          {/if}
        {/each}
      </div>
      <div>
        {#each outputs as output}
          {@const color = resolveHandleColor(output)}
          {#if output === "unit"}
            <div class="text-right text-[1.55rem] leading-none mr-5" style:color>▸</div>
          {:else}
            <div class="text-right mr-7" style:color>
              {output}
            </div>
          {/if}
        {/each}
      </div>
    </div>
    <div
      class="w-full grow flex flex-col gap-2 overflow-hidden min-h-0"
      style:max-height={ht ? undefined : `${DEFAULT_MAX_NODE_HEIGHT}px`}
    >
      <ScrollArea class="h-full nowheel" scrollbarYClasses="nodrag" scrollbarXClasses="nodrag">
        {@render contents()}
      </ScrollArea>
    </div>
    {#if showErr}
      {@const errLabelColor = resolveHandleColor("err")}
      <div class="text-right mr-5 mb-2" style:color={errLabelColor}>err</div>
    {/if}
  </div>
</div>

{#each inputs as input, idx}
  <Handle
    id={input}
    type="target"
    position={Position.Left}
    style="top: {idx * HANDLE_GAP + handleOffset}px; left: {HANDLE_INSET}px; {handleStyle(
      'input',
      input,
    )}"
  />
{/each}
{#each outputs as output, idx}
  <Handle
    id={output}
    type="source"
    position={Position.Right}
    style="top: {idx * HANDLE_GAP + handleOffset}px; right: {HANDLE_INSET}px; {handleStyle(
      'output',
      output,
    )}"
  />
{/each}
{#if showErr}
  <Handle
    id="err"
    type="source"
    position={Position.Right}
    style="top: {(ht ?? height ?? 100) - 20}px; right: {HANDLE_INSET}px; {handleStyle(
      'output',
      'err',
    )}"
  />
{/if}

<style>
  /* The cards are translucent as a layer, not one by one: where two of them
     overlap they then show as one area, not a darker band. */
  :global(.svelte-flow__viewport-back) {
    opacity: 0.6;
  }

  .custom-bg {
    --md-code-bg: color-mix(in srgb, currentColor 12%, transparent);
    --md-border: color-mix(in srgb, currentColor 35%, transparent);
    --md-muted-fg: color-mix(in srgb, currentColor 75%, transparent);
  }
</style>
