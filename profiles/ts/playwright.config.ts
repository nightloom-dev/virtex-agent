import { defineConfig } from '@playwright/test';

// Один файл e2e/ac-<n>.spec.ts на сценарий из docs/spec/ACCEPTANCE.md.
// Порт свой у каждой worktree (воркеры гоняют e2e параллельно): $PORT или из пути — та же формула, что в
// `scripts/hydrate worker`. Когда появится приложение — раскомментируй webServer (команда запуска из M0).
const port = Number(process.env.PORT) || 4000 + [...process.cwd()].reduce((h, c) => (h * 31 + (c.codePointAt(0) ?? 0)) % 1000, 7);

export default defineConfig({
  testDir: 'e2e',
  testMatch: '*.spec.ts',
  retries: 1,
  use: {
    baseURL: process.env.E2E_BASE_URL ?? `http://localhost:${port}`,
    // В облачном образе Chrome уже есть ($CHROME_PATH), а сайт с браузерами Playwright закрыт сетью «Limited».
    launchOptions: process.env.CHROME_PATH ? { executablePath: process.env.CHROME_PATH } : {},
  },
  // port, не url: Playwright не считает ответ 404 на / готовностью сервера.
  // webServer: { command: 'npm run start', port, env: { PORT: String(port) }, reuseExistingServer: false },
});
