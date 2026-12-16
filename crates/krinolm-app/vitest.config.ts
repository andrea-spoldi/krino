import { defineConfig } from "vitest/config";

// Unit tests cover plain TypeScript modules only (no DOM, no Solid plugin).
export default defineConfig({
  test: { environment: "node", include: ["src/**/*.test.ts"] },
});
