import type { ModuleDefinition, PortMode } from "tauri-plugin-modular-agent-api";

export function portMode(
  def: ModuleDefinition | null | undefined,
  direction: "input" | "output",
  port: string,
): PortMode {
  return def?.port_modes?.[direction === "input" ? "inputs" : "outputs"]?.[port] ?? "value";
}

export function compatiblePorts(source: PortMode, target: PortMode): boolean {
  return source === target || source === "both" || target === "both";
}

export function portModeLabel(mode: PortMode): string {
  return mode === "stream"
    ? "Stream — values and an explicit end"
    : mode === "both"
      ? "Value / Stream"
      : "Value";
}
