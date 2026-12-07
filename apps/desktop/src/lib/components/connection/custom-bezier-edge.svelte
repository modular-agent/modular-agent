<script lang="ts">
  import { untrack } from "svelte";
  import { Spring } from "svelte/motion";

  import { BaseEdge, getBezierEdgeCenter, type EdgeProps } from "@xyflow/svelte";

  import { useEditor } from "$lib/components/patch-editor/context.svelte";
  import { connKey } from "$lib/components/patch-editor/merge";
  import { sharedModuleEvents } from "$lib/shared.svelte";

  import { controlPoint, outward } from "./bezier-utils";

  let {
    id,
    sourceX,
    sourceY,
    sourcePosition,
    targetX,
    targetY,
    targetPosition,
    source,
    sourceHandleId,
    target,
    targetHandleId,
    style,
    interactionWidth,
    label,
    labelStyle,
    markerStart,
    markerEnd,
  }: EdgeProps = $props();

  const editor = useEditor();

  // Joins a per-instance module to a shared one past Enter Instance and Exit
  // Instance: it stays in the patch and delivers nothing.
  const invalid = $derived(
    editor.invalidConnKeys.has(connKey(source, sourceHandleId, target, targetHandleId)),
  );

  // Both ends, so an invalid connection, which has one end on the shared side,
  // keeps the width of a shared one.
  const instanceSide = $derived(
    editor.isInstancePort(source, "output", sourceHandleId) &&
      editor.isInstancePort(target, "input", targetHandleId),
  );

  // The connection ends at the ring of a port that has one, not at the handle
  // inside it.
  const sourceOutset = $derived(editor.portRingOutset(source, "output", sourceHandleId));
  const targetOutset = $derived(editor.portRingOutset(target, "input", targetHandleId));

  let pathData = $derived.by(() => {
    const [sx, sy] = outward(sourcePosition, sourceX, sourceY, sourceOutset);
    const [tx, ty] = outward(targetPosition, targetX, targetY, targetOutset);
    const [scx, scy] = controlPoint(sourcePosition, sx, sy, tx, ty);
    const [tcx, tcy] = controlPoint(targetPosition, tx, ty, sx, sy);
    const path = `M${sx},${sy} C${scx},${scy} ${tcx},${tcy} ${tx},${ty}`;
    const [labelX, labelY] = getBezierEdgeCenter({
      sourceX: sx,
      sourceY: sy,
      targetX: tx,
      targetY: ty,
      sourceControlX: scx,
      sourceControlY: scy,
      targetControlX: tcx,
      targetControlY: tcy,
    });
    return { path, labelX, labelY };
  });

  // Same spring as the receiving node's glow (node-base.svelte) so the two read
  // as one event.
  let flash = new Spring(0, { stiffness: 0.03, damping: 1.0 });
  let lastSeq = 0;

  // Read without getModule(): creating entries is the module nodes' job.
  const targetInput = $derived(sharedModuleEvents.modules[target]?.input);

  $effect(() => {
    const input = targetInput;
    if (!input?.seq) return;
    untrack(() => {
      if (input.seq <= lastSeq) return;
      lastSeq = input.seq;
      if (input.port !== targetHandleId) return;
      flash.set(1, { instant: true });
      flash.target = 0;
    });
  });

  // The edge colour lives inside the style string built by connectionSpecToEdge.
  const strokeColor = $derived(
    /stroke:\s*([^;]+)/.exec(style ?? "")?.[1]?.trim() ?? "var(--color-connection-default)",
  );

  // Glow only — stroke-width is set in CSS, and overriding it here thins the line.
  const edgeStyle = $derived(
    flash.current > 0.02
      ? `${style ?? ""} filter: drop-shadow(0 0 ${flash.current * 10}px ${strokeColor});`
      : style,
  );
</script>

{#if invalid}
  <path class="invalid-outline" d={pathData.path} />
{/if}
<BaseEdge
  {id}
  path={pathData.path}
  labelX={pathData.labelX}
  labelY={pathData.labelY}
  {label}
  {labelStyle}
  {markerStart}
  {markerEnd}
  interactionWidth={interactionWidth ?? (instanceSide ? 20 : 8)}
  style={edgeStyle}
  class={instanceSide ? "instance-side" : undefined}
/>

<style>
  /* Wider than the 8px wire, so it shows as a red border along both sides. */
  .invalid-outline {
    fill: none;
    stroke: var(--color-destructive);
    stroke-width: 14px;
    stroke-linecap: round;
  }
</style>
