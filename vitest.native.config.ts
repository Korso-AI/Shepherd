import { defineConfig } from "vitest/config";

export default defineConfig({
  test: {
    include: ["tools/team/**/*.test.ts", "tools/team/**/*.native.ts"],
    fileParallelism: false,
    passWithNoTests: false,
    testTimeout: 45_000,
  },
});
