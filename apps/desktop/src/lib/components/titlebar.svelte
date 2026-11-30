<script lang="ts">
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import { ask, open } from "@tauri-apps/plugin-dialog";

  import { onMount } from "svelte";

  import ChevronDownIcon from "@lucide/svelte/icons/chevron-down";
  import CopyIcon from "@lucide/svelte/icons/copy";
  import FolderIcon from "@lucide/svelte/icons/folder";
  import MinusIcon from "@lucide/svelte/icons/minus";
  import SquareIcon from "@lucide/svelte/icons/square";
  import XIcon from "@lucide/svelte/icons/x";
  import { toast } from "svelte-sonner";

  import logo from "$lib/assets/logo.png";
  import Menubar from "$lib/components/patch-editor/menubar.svelte";
  import PatchName from "$lib/components/patch-editor/patch-name.svelte";
  import RunSwitch from "$lib/components/run-switch.svelte";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import { getWorkspace, switchWorkspace, type WorkspaceInfo } from "$lib/modular_agent";
  import { tabStore } from "$lib/tab-store.svelte";
  import { titlebarState } from "$lib/titlebar-state.svelte";

  const isMacos = navigator.userAgent.includes("Mac");

  let isMaximized = $state(false);
  let isFullscreen = $state(false);

  let workspace = $state<WorkspaceInfo | null>(null);

  const folderName = (dir: string) => dir.split(/[\\/]/).findLast(Boolean) ?? dir;
  const workspaceName = $derived(
    workspace ? (workspace.home ? "Home" : folderName(workspace.dir)) : "",
  );
  // Home has its own menu item.
  const recentWorkspaces = $derived(
    workspace?.recent.filter((dir) => dir !== workspace?.home_dir) ?? [],
  );

  $effect(() => {
    document.documentElement.style.setProperty("--titlebar-height", isFullscreen ? "0px" : "32px");
  });

  onMount(() => {
    const currentWindow = getCurrentWindow();

    // Initialize state
    currentWindow.isMaximized().then((v) => (isMaximized = v));
    currentWindow.isFullscreen().then((v) => (isFullscreen = v));
    getWorkspace().then((v) => (workspace = v));

    // Listen for resize events to track maximized/fullscreen
    const unlistenResize = currentWindow.onResized(async () => {
      isMaximized = await currentWindow.isMaximized();
      isFullscreen = await currentWindow.isFullscreen();
    });

    return () => {
      unlistenResize.then((fn) => fn());
    };
  });

  // One process serves one workspace, so switching restarts the app: running
  // patches stop and unsaved edits are lost.
  async function switchTo(dir: string) {
    try {
      if (
        Object.values(tabStore.dirtyMap).some(Boolean) &&
        !(await ask("Unsaved changes in open patches will be lost.", {
          title: "Switch Workspace",
          kind: "warning",
          okLabel: "Switch",
        }))
      ) {
        return;
      }
      await switchWorkspace(dir);
    } catch (e) {
      toast.error("Failed to switch workspace", { description: String(e) });
      console.error("Failed to switch workspace:", e);
    }
  }

  async function openWorkspace() {
    const dir = await open({
      directory: true,
      title: "Open Workspace",
      defaultPath: workspace?.dir,
    });
    if (dir && dir !== workspace?.dir) await switchTo(dir);
  }

  function handleMinimize() {
    getCurrentWindow().minimize();
  }

  function handleToggleMaximize() {
    getCurrentWindow().toggleMaximize();
  }

  function handleClose() {
    getCurrentWindow().close();
  }

  async function handleStart() {
    await titlebarState.onStart?.();
  }

  async function handleStop() {
    await titlebarState.onStop?.();
  }
</script>

{#if !isFullscreen}
  <div
    data-tauri-drag-region
    class="relative flex items-center h-8 bg-sidebar text-sidebar-foreground border-b border-sidebar-border select-none shrink-0"
  >
    <!-- macOS traffic light padding -->
    {#if isMacos}
      <div class="w-[70px] shrink-0"></div>
    {/if}

    <!-- Left: Logo + File menu -->
    <div class="flex items-center shrink-0 z-10">
      <div class="flex items-center px-2">
        <img src={logo} alt="logo" class="size-5" />
      </div>

      {#if titlebarState.showMenubar}
        <div>
          <Menubar
            onShowNewDialog={titlebarState.onShowNewDialog ?? (() => {})}
            onSavePatch={titlebarState.onSavePatch ?? (() => {})}
            onShowSaveAsDialog={titlebarState.onShowSaveAsDialog ?? (() => {})}
            onImportPatch={titlebarState.onImportPatch ?? (() => {})}
            onExportPatch={titlebarState.onExportPatch ?? (() => {})}
          />
        </div>
      {/if}

      {#if workspace}
        <DropdownMenu.Root>
          <DropdownMenu.Trigger
            class="flex h-8 max-w-48 items-center gap-1 px-2 text-xs text-muted-foreground outline-none hover:text-foreground focus-visible:text-foreground"
            title={workspace.dir}
          >
            <FolderIcon class="size-3.5 shrink-0" />
            <span class="truncate">{workspaceName}</span>
            <ChevronDownIcon class="size-3 shrink-0" />
          </DropdownMenu.Trigger>
          <DropdownMenu.Content align="start" class="max-w-96 min-w-56">
            <DropdownMenu.Item onclick={openWorkspace}>Open Workspace…</DropdownMenu.Item>
            {#if !workspace.home && workspace.home_dir}
              {@const home = workspace.home_dir}
              <DropdownMenu.Item title={home} onclick={() => switchTo(home)}>
                Home
              </DropdownMenu.Item>
            {/if}
            {#if recentWorkspaces.length > 0}
              <DropdownMenu.Separator />
              <DropdownMenu.Label>Recent</DropdownMenu.Label>
              {#each recentWorkspaces as dir (dir)}
                <DropdownMenu.Item title={dir} onclick={() => switchTo(dir)}>
                  <span class="shrink-0">{folderName(dir)}</span>
                  <span class="truncate text-xs text-muted-foreground">{dir}</span>
                </DropdownMenu.Item>
              {/each}
            {/if}
          </DropdownMenu.Content>
        </DropdownMenu.Root>
      {/if}
    </div>

    <!-- Center: Patch name / Title (absolutely centered, independent of actions) -->
    <div class="absolute inset-x-0 flex items-center justify-center h-full pointer-events-none">
      {#if titlebarState.showMenubar}
        <div
          class="pointer-events-auto min-w-0 max-w-[max(120px,min(400px,100vw-420px))] overflow-hidden"
        >
          <PatchName name={titlebarState.patchName} dirty={titlebarState.dirty} />
        </div>
      {:else}
        <span class="text-sm font-semibold truncate">{titlebarState.title}</span>
      {/if}
    </div>

    <!-- Spacer (drag region) -->
    <div data-tauri-drag-region class="flex-1"></div>

    <!-- Actions + Status (right-aligned, before window controls) -->
    {#if titlebarState.showActions}
      <div class="flex items-center shrink-0 z-10 mr-2">
        <RunSwitch running={titlebarState.running} onStart={handleStart} onStop={handleStop} />
      </div>
    {/if}

    <!-- Window controls (Windows/Linux only) -->
    {#if !isMacos}
      <div class="flex items-center shrink-0 z-10">
        <button
          onclick={handleMinimize}
          class="inline-flex items-center justify-center h-8 w-11 hover:bg-accent hover:text-accent-foreground"
          aria-label="Minimize"
        >
          <MinusIcon class="size-4" />
        </button>
        <button
          onclick={handleToggleMaximize}
          class="inline-flex items-center justify-center h-8 w-11 hover:bg-accent hover:text-accent-foreground"
          aria-label={isMaximized ? "Restore" : "Maximize"}
        >
          {#if isMaximized}
            <CopyIcon class="size-3.5" />
          {:else}
            <SquareIcon class="size-3.5" />
          {/if}
        </button>
        <button
          onclick={handleClose}
          class="inline-flex items-center justify-center h-8 w-11 hover:bg-destructive hover:text-white"
          aria-label="Close"
        >
          <XIcon class="size-4" />
        </button>
      </div>
    {/if}
  </div>
{/if}
