// Loaded by the desktop app through virtual:module-ui.
import type { NodeStyle } from "@modular-agent/widget-kit";

export const ui: {
  nodeStyles: Record<string, NodeStyle>;
} = {
  nodeStyles: {
    // Sticky-note look: translucent body so the canvas shows through.
    "modular_agent_std::ui::NoteModule": {
      bodyBackground: (color) =>
        `color-mix(in srgb, ${color} 85%, transparent)`,
    },
  },
};
