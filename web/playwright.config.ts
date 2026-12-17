import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: 'e2e',
  testMatch: '**/*.spec.ts',
  fullyParallel: true,
  // one stack per worker; stacks on OpenSearch share the cluster's argus-* indices, so only one then
  // One stack per OpenSearch cluster at a time.
  workers: 1,
  retries: 0, // a retry that passes would hide instability: flaky tests fail
  timeout: 45_000,
  expect: { timeout: 10_000 },
  reporter: [['list']],
  outputDir: '/var/tmp/argus-s5-pw-results',
  use: { trace: 'retain-on-failure', screenshot: 'only-on-failure', locale: 'ja-JP', timezoneId: 'Asia/Tokyo' },
  projects: [
    { name: 'chromium', use: { browserName: 'chromium' } },
    // Firefox runs the smoke subset only, and only when asked for (ARGUS_FIREFOX=1)
    ...(process.env.ARGUS_FIREFOX === '1'
      ? [{ name: 'firefox', grep: /@smoke/, use: { browserName: 'firefox' as const } }]
      : [])
  ]
});
