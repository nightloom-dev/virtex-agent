import { defineConfig } from 'vitest/config';

// Unit-тесты — только src/ и tests/. e2e/ гоняет Playwright, worktree воркеров (.claude/, .longhaul/tmp/) — свои.
export default defineConfig({
  test: { include: ['src/**/*.test.ts', 'tests/**/*.test.ts'] },
});
