<script lang="ts">
  import EllipsisVerticalIcon from "@lucide/svelte/icons/ellipsis-vertical";
  import { startPatch, stopPatch } from "tauri-plugin-modular-agent-api";

  import RunSwitch from "$lib/components/run-switch.svelte";
  import { Button } from "$lib/components/ui/button";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu";
  import { loadedPatchesStore } from "$lib/loaded-patches-store.svelte";
  import { setPatchAutoStart } from "$lib/modular_agent";

  type Props = {
    id: string;
    name: string;
    running: boolean | undefined;
    run_on_start?: boolean | undefined;
  };

  let { id, name, running, run_on_start }: Props = $props();

  async function handleRunOnStart() {
    await setPatchAutoStart(name, !run_on_start);
    // No event says the workspace's auto-start list changed
    await loadedPatchesStore.refresh();
  }
</script>

<div class="flex items-center justify-end gap-2">
  <!-- `running` follows the store, which re-reads on the backend's event -->
  <RunSwitch
    running={running ?? false}
    onStart={() => startPatch(id)}
    onStop={() => stopPatch(id)}
  />

  <DropdownMenu.Root>
    <DropdownMenu.Trigger>
      {#snippet child({ props })}
        <Button {...props} variant="ghost" size="icon" class="relative size-8 p-0">
          <span class="sr-only">Open menu</span>
          <EllipsisVerticalIcon />
        </Button>
      {/snippet}
    </DropdownMenu.Trigger>
    <DropdownMenu.Content>
      <DropdownMenu.Item onclick={handleRunOnStart}>Run on Start</DropdownMenu.Item>
    </DropdownMenu.Content>
  </DropdownMenu.Root>
</div>
