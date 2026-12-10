<script lang="ts">
  import * as ContextMenu from "$lib/components/ui/context-menu/index.js";

  let {
    enabled = false,
    hasSelection = false,
    onlayout,
  }: {
    enabled?: boolean;
    hasSelection?: boolean;
    onlayout?: (scope: "all" | "selection") => void;
  } = $props();
</script>

<ContextMenu.Item
  inset
  disabled={!enabled}
  onclick={() => onlayout?.(hasSelection ? "selection" : "all")}
>
  {hasSelection ? "Layout selection" : "Layout patch"}
</ContextMenu.Item>
