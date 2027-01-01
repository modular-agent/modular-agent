<script lang="ts">
  import { onMount } from "svelte";

  import { PatchList, PatchListEmpty } from "$lib/components/patch-list";
  import { loadedPatchesStore } from "$lib/loaded-patches-store.svelte";
  import { patchTreeStore } from "$lib/patch-tree-store.svelte";
  import { titlebarState } from "$lib/titlebar-state.svelte";

  onMount(() => {
    titlebarState.reset();
    titlebarState.title = "Open Patches";
    return loadedPatchesStore.watch();
  });
</script>

<div class="flex flex-col p-4 gap-4 w-full h-full">
  <header class="flex-none">
    <div class="text-lg font-semibold">Open Patches</div>
  </header>
  <!-- A patch made over MCP is loaded before it has a file. -->
  {#if patchTreeStore.isEmpty && loadedPatchesStore.patches.length === 0}
    <PatchListEmpty />
  {:else}
    <PatchList patches={loadedPatchesStore.patches} />
  {/if}
</div>
