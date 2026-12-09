<script lang="ts">
  import { onDestroy } from "svelte";

  import { NodeResizer } from "@xyflow/svelte";
  import type { NodeProps, ResizeDragEvent, ResizeParams } from "@xyflow/svelte";
  import type { FrameSpec, InstanceId } from "tauri-plugin-modular-agent-api";

  import { Badge } from "$lib/components/ui/badge/index.js";
  import * as Select from "$lib/components/ui/select/index.js";
  import { FRAME_DRAG_HANDLE, type Rect } from "$lib/frames";

  import { useEditor } from "./context.svelte";
  import { findInstance, instanceKey } from "./instances";

  type Props = NodeProps & {
    data: FrameSpec;
  };

  let { data, selected }: Props = $props();

  const editor = useEditor();

  // --- Resize ---

  let resizeStart: Rect | null = null;
  let clearResizeGuard: (() => void) | null = null;

  function rectOf({ x, y, width, height }: ResizeParams): Rect {
    return { x, y, width, height };
  }

  function onResizeStart(_event: ResizeDragEvent, params: ResizeParams) {
    resizeStart = rectOf(params);
    // A frame is not tied to the grid: `resizing` turns the canvas-wide snap
    // off. xyflow calls onResizeEnd only when the size changed, so the flag is
    // also dropped when the pointer is released (as in node-base).
    editor.resizing = true;
    const clear = () => {
      editor.resizing = false;
      window.removeEventListener("mouseup", clear);
      window.removeEventListener("touchend", clear);
      clearResizeGuard = null;
    };
    clearResizeGuard = clear;
    window.addEventListener("mouseup", clear);
    window.addEventListener("touchend", clear);
  }

  function onResizeEnd(_event: ResizeDragEvent, params: ResizeParams) {
    const start = resizeStart;
    resizeStart = null;
    if (start) void editor.handleFrameResizeEnd(data.id, start, rectOf(params));
  }

  onDestroy(() => clearResizeGuard?.());

  // --- Name ---

  // The name is text until it is double-clicked: an input there would take
  // the clicks and drags the header selects and moves the frame by.
  let renaming = $state(false);
  let renameCancelled = false;

  function startRename() {
    if (editor.readonly) return;
    renameCancelled = false;
    renaming = true;
  }

  function endRename(value: string) {
    renaming = false;
    if (renameCancelled) return;
    void editor.updateFrame(data.id, "title", data.title ?? null, value.trim() || null);
  }

  function renameKeydown(event: KeyboardEvent) {
    if (event.isComposing) return;
    if (event.key === "Escape") renameCancelled = true;
    if (event.key === "Enter" || event.key === "Escape") {
      (event.currentTarget as HTMLElement).blur();
    }
  }

  // --- Instances ---

  const PRIMARY = "";
  const STALE_HINT =
    "The patch has changed since this instance was made. It keeps running the modules and connections it was made with.";

  const instances = $derived(editor.instances.filter((instance) => instance.frame === data.id));
  const shownId = $derived(editor.shownInstances[data.id]);
  const shown = $derived(
    shownId ? findInstance(instances, { frame: data.id, id: shownId }) : undefined,
  );

  // A scoped instance is named by a generated id, which says nothing beyond
  // telling one from another.
  function label(id: InstanceId): string {
    return id.lifetime === "scoped" ? `call ${id.value.slice(0, 8)}` : id.value;
  }

  function select(key: string) {
    const instance = instances.find((i) => instanceKey(i) === key);
    void editor.selectInstance(data.id, instance?.id ?? null);
  }

  function commitOnEnter(event: KeyboardEvent) {
    if (event.key === "Enter" && !event.isComposing) (event.currentTarget as HTMLElement).blur();
  }
</script>

<NodeResizer
  isVisible={selected && !editor.readonly}
  minWidth={160}
  minHeight={80}
  {onResizeStart}
  {onResizeEnd}
/>
<div class="frame h-full w-full rounded-xl" class:selected>
  <div
    class="{FRAME_DRAG_HANDLE} flex items-center gap-3 rounded-t-xl px-3 py-1 text-xs text-muted-foreground"
  >
    {#if renaming}
      <input
        class="nodrag min-w-0 flex-1 rounded border border-border bg-background px-1 font-medium text-foreground outline-none"
        aria-label="Frame name"
        value={data.title ?? ""}
        onkeydown={renameKeydown}
        onblur={(e) => endRename(e.currentTarget.value)}
        {@attach (input) => {
          input.focus();
          input.select();
        }}
      />
    {:else}
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <span
        class="min-w-0 flex-1 truncate font-medium"
        class:text-foreground={!!data.title}
        title="Double-click to rename"
        ondblclick={startRename}
      >
        {data.title || "Frame"}
      </span>
    {/if}
    {#if instances.length > 0}
      {#if shown?.stale}
        <Badge variant="outline" class="bg-background" title={STALE_HINT}>Outdated</Badge>
      {/if}
      <Select.Root
        type="single"
        value={shownId ? instanceKey({ frame: data.id, id: shownId }) : PRIMARY}
        onValueChange={select}
      >
        <Select.Trigger
          size="sm"
          aria-label="Instance"
          class="nodrag h-6 max-w-48 flex-none bg-background text-xs"
        >
          <span class="truncate">{shownId ? label(shownId) : "Primary"}</span>
        </Select.Trigger>
        <Select.Content class="max-h-80">
          <Select.Item value={PRIMARY}>Primary</Select.Item>
          {#each instances as instance (instanceKey(instance))}
            <Select.Item value={instanceKey(instance)}>
              <span class="truncate">{label(instance.id)}</span>
              {#if instance.stale}
                <span class="text-muted-foreground text-xs" title={STALE_HINT}>outdated</span>
              {/if}
            </Select.Item>
          {/each}
        </Select.Content>
      </Select.Root>
    {/if}
    <label class="flex flex-none items-center gap-1">
      key
      <input
        class="nodrag w-28 rounded border border-border bg-background px-1 text-foreground outline-none"
        title="Dot-separated path to the key in a value entering the frame. The key names the instance the value goes to."
        value={data.key ?? ""}
        disabled={editor.readonly}
        onkeydown={commitOnEnter}
        onchange={(e) =>
          editor.updateFrame(data.id, "key", data.key ?? "", e.currentTarget.value.trim())}
      />
    </label>
  </div>
</div>

<style>
  /* The area of a frame belongs to the canvas: adding a module there, the
     pane's menu, panning and box selection all start on the pane. Only the
     header and the resize controls take the pointer. */
  :global(.svelte-flow__node.svelte-flow__node-frame) {
    pointer-events: none !important;
  }
  :global(.svelte-flow__node-frame .svelte-flow__resize-control) {
    pointer-events: all;
  }
  :global(.svelte-flow__node-frame .frame-header) {
    pointer-events: all;
    cursor: grab;
    background-color: color-mix(in srgb, var(--color-foreground) 8%, transparent);
  }
  .frame {
    border: 2px dashed var(--color-border);
    background-color: color-mix(in srgb, var(--color-foreground) 4%, transparent);
  }
  .frame.selected {
    border-color: var(--color-ring);
  }
</style>
