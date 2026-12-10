<script lang="ts">
  import * as ContextMenu from "$lib/components/ui/context-menu/index.js";
  import { formatHotkey, getHotkeyKey, type ResolvedHotkeys } from "$lib/hotkeys";

  import AutoLayoutMenu from "./auto-layout-menu.svelte";

  let {
    open = $bindable(false),
    x = 0,
    y = 0,
    running = false,
    snapEnabled = false,
    hotkeys = [],
    onstart,
    onstop,
    onnew,
    onsave,
    onsaveas,
    onimport,
    onexport,
    canUndo = false,
    canRedo = false,
    onundo,
    onredo,
    onpaste,
    onaddmodule,
    onaddframe,
    oncopyframeid,
    ondeleteframe,
    ontogglesnap,
    canAutoLayout = false,
    hasLayoutSelection = false,
    onautolayout,
  }: {
    open: boolean;
    x: number;
    y: number;
    running: boolean;
    snapEnabled: boolean;
    hotkeys: ResolvedHotkeys;
    onstart?: () => void;
    onstop?: () => void;
    onnew?: () => void;
    onsave?: () => void;
    onsaveas?: () => void;
    onimport?: () => void;
    onexport?: () => void;
    canUndo: boolean;
    canRedo: boolean;
    onundo?: () => void;
    onredo?: () => void;
    onpaste?: () => void;
    onaddmodule?: () => void;
    onaddframe?: () => void;
    // Both set when the menu was opened on a frame.
    oncopyframeid?: () => void;
    ondeleteframe?: () => void;
    ontogglesnap?: () => void;
    canAutoLayout?: boolean;
    hasLayoutSelection?: boolean;
    onautolayout?: (scope: "all" | "selection") => void;
  } = $props();

  const anchor = $derived({
    getBoundingClientRect: () => DOMRect.fromRect({ x, y, width: 0, height: 0 }),
  });

  function handle(fn?: () => void) {
    fn?.();
    open = false;
  }

  function hk(id: string): string {
    return formatHotkey(getHotkeyKey(hotkeys, id));
  }
</script>

<ContextMenu.Root bind:open>
  <ContextMenu.Trigger class="hidden" />
  <ContextMenu.Content
    class="w-52"
    strategy="fixed"
    updatePositionStrategy="always"
    customAnchor={anchor}
  >
    {#if running}
      <ContextMenu.Item inset onclick={() => handle(onstop)}>
        Stop
        <ContextMenu.Shortcut>{hk("editor.toggle_run")}</ContextMenu.Shortcut>
      </ContextMenu.Item>
    {:else}
      <ContextMenu.Item inset onclick={() => handle(onstart)}>
        Play
        <ContextMenu.Shortcut>{hk("editor.toggle_run")}</ContextMenu.Shortcut>
      </ContextMenu.Item>
    {/if}
    <ContextMenu.Separator />
    <ContextMenu.Item inset onclick={() => handle(onaddmodule)}>
      Add module
      <ContextMenu.Shortcut>{hk("editor.add_module")}</ContextMenu.Shortcut>
    </ContextMenu.Item>
    <ContextMenu.Item inset onclick={() => handle(onaddframe)}>Add frame</ContextMenu.Item>
    {#if oncopyframeid}
      <ContextMenu.Item inset onclick={() => handle(oncopyframeid)}>Copy frame id</ContextMenu.Item>
    {/if}
    {#if ondeleteframe}
      <ContextMenu.Item inset onclick={() => handle(ondeleteframe)}>Delete frame</ContextMenu.Item>
    {/if}
    <ContextMenu.Separator />
    <ContextMenu.Item inset disabled={!canUndo} onclick={() => handle(onundo)}>
      Undo
      <ContextMenu.Shortcut>{hk("editor.undo")}</ContextMenu.Shortcut>
    </ContextMenu.Item>
    <ContextMenu.Item inset disabled={!canRedo} onclick={() => handle(onredo)}>
      Redo
      <ContextMenu.Shortcut>{hk("editor.redo")}</ContextMenu.Shortcut>
    </ContextMenu.Item>
    <ContextMenu.Separator />
    <ContextMenu.Item inset onclick={() => handle(onpaste)}>
      Paste
      <ContextMenu.Shortcut>{hk("editor.paste")}</ContextMenu.Shortcut>
    </ContextMenu.Item>
    <ContextMenu.Separator />
    <AutoLayoutMenu
      enabled={canAutoLayout}
      hasSelection={hasLayoutSelection}
      onlayout={(scope) => {
        onautolayout?.(scope);
        open = false;
      }}
    />
    <ContextMenu.Sub>
      <ContextMenu.SubTrigger inset>File</ContextMenu.SubTrigger>
      <ContextMenu.SubContent>
        <ContextMenu.Item onclick={() => handle(onnew)}>New</ContextMenu.Item>
        <ContextMenu.Item onclick={() => handle(onsave)}>Save</ContextMenu.Item>
        <ContextMenu.Item onclick={() => handle(onsaveas)}>Save as...</ContextMenu.Item>
        <ContextMenu.Separator />
        <ContextMenu.Item onclick={() => handle(onimport)}>Import</ContextMenu.Item>
        <ContextMenu.Item onclick={() => handle(onexport)}>Export</ContextMenu.Item>
      </ContextMenu.SubContent>
    </ContextMenu.Sub>
    <ContextMenu.Sub>
      <ContextMenu.SubTrigger inset>View</ContextMenu.SubTrigger>
      <ContextMenu.SubContent>
        <ContextMenu.CheckboxItem
          checked={snapEnabled}
          onCheckedChange={() => handle(ontogglesnap)}
        >
          Snap to Grid
        </ContextMenu.CheckboxItem>
      </ContextMenu.SubContent>
    </ContextMenu.Sub>
  </ContextMenu.Content>
</ContextMenu.Root>
