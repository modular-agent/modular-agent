<script lang="ts">
  import { untrack } from "svelte";
  import { Spring } from "svelte/motion";

  type Props = {
    // Seq of the last value the port took or sent (shared.svelte.ts).
    seq: number | undefined;
  };

  let { seq }: Props = $props();

  let light = new Spring(0, { stiffness: 0.03, damping: 1.0 });

  // Starts at the seq the port has when it is mounted: a node mounted again
  // (an instance put on the canvas) does not light up for a value from before.
  let lastSeq = untrack(() => seq ?? 0);

  $effect(() => {
    if (seq === undefined || seq <= lastSeq) return;
    lastSeq = seq;
    light.set(1, { instant: true });
    light.target = 0;
  });
</script>

<!-- A child of the handle: `inset: 0` is the area inside the handle's border. -->
{#if light.current > 0.02}
  <div
    class="light"
    style:opacity={light.current}
    style:box-shadow="0 0 {light.current * 6}px var(--color-module-highlight)"
  ></div>
{/if}

<style>
  .light {
    position: absolute;
    inset: 0;
    border-radius: 50%;
    background-color: var(--color-module-highlight);
    pointer-events: none;
  }
</style>
