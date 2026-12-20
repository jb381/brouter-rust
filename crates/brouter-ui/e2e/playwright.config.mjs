import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig, devices } from "@playwright/test";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "../../..");

const port = Number(process.env.BROUTER_E2E_PORT || 17789);
const baseURL = process.env.BROUTER_E2E_URL || `http://127.0.0.1:${port}`;
const brouterBin =
  process.env.BROUTER_BIN || path.join(repoRoot, "target/release/brouter");
const uiDir =
  process.env.BROUTER_UI_DIR || path.join(repoRoot, "crates/brouter-ui/dist");
const profilesDir = path.join(repoRoot, "fixtures/profiles2");

// Prefer segments-full when available locally, fall back to smaller segments/
const fullSegments = path.join(repoRoot, "segments-full");
const defaultSegments = fs.existsSync(fullSegments)
  ? fullSegments
  : path.join(repoRoot, "segments");
const segmentsDir = process.env.BROUTER_SEGMENTS || defaultSegments;
const customProfilesDir = path.join(os.tmpdir(), `brouter-e2e-custom-${process.pid}`);
fs.mkdirSync(customProfilesDir, { recursive: true });

// Auto-detect an already-cached Chromium binary if Playwright's default revision isn't installed
function findCachedChromium() {
  if (process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH) {
    return process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH;
  }
  const cacheDir = path.join(os.homedir(), ".cache/ms-playwright");
  if (!fs.existsSync(cacheDir)) return undefined;
  const dirs = fs
    .readdirSync(cacheDir)
    .filter((d) => d.startsWith("chromium-"))
    .sort()
    .reverse();
  for (const d of dirs) {
    for (const rel of ["chrome-linux64/chrome", "chrome-linux/chrome", "chrome"]) {
      const candidate = path.join(cacheDir, d, rel);
      if (fs.existsSync(candidate)) return candidate;
    }
  }
  return undefined;
}

const executablePath = findCachedChromium();

const workers = process.env.PLAYWRIGHT_WORKERS
  ? Number(process.env.PLAYWRIGHT_WORKERS)
  : process.env.CI
    ? 4
    : 2;

export default defineConfig({
  testDir: "./tests",
  timeout: 45_000,
  expect: {
    timeout: 12_000,
  },
  fullyParallel: true,
  workers,
  retries: process.env.CI ? 1 : 0,
  reporter: [["list"], ["html", { open: "never" }]],
  use: {
    baseURL,
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
    launchOptions: executablePath ? { executablePath } : undefined,
  },
  projects: [
    {
      name: "chromium-desktop",
      testIgnore: /07_frontend_performance\.spec\.mjs$/,
      use: {
        ...devices["Desktop Chrome"],
        viewport: { width: 1440, height: 900 },
      },
    },
    {
      name: "chromium-perf",
      testMatch: /07_frontend_performance\.spec\.mjs$/,
      dependencies: ["chromium-desktop"],
      fullyParallel: false,
      use: {
        ...devices["Desktop Chrome"],
        viewport: { width: 1440, height: 900 },
      },
    },
  ],
  webServer: process.env.BROUTER_E2E_URL
    ? undefined
    : {
        command: `"${brouterBin}" serve --segments "${segmentsDir}" --profiles "${profilesDir}" --custom-profiles "${customProfilesDir}" --ui-dir "${uiDir}" --bind 127.0.0.1:${port} --threads 4 --timeout-secs 30 --no-mcp`,
        url: `${baseURL}/api/profiles`,
        reuseExistingServer: false,
        timeout: 20_000,
      },
});
