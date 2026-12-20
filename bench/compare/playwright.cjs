// Direct Playwright reference. Keep the controller in the measured process tree.
const path = require('node:path');
const readline = require('node:readline');
const [tools, executablePath, width, height, dpr] = process.argv.slice(2);
const { chromium } = require(path.join(tools, 'node_modules', 'playwright'));

async function main() {
  const browser = await chromium.launch({ executablePath, headless: true });
  const context = await browser.newContext({
    viewport: { width: Number(width), height: Number(height) },
    deviceScaleFactor: Number(dpr),
  });
  const pages = new Map();
  let next = 0;
  for await (const line of readline.createInterface({ input: process.stdin })) {
    const { id, method, params } = JSON.parse(line);
    const page = pages.get(params.tab);
    try {
      let result = null;
      switch (method) {
        case 'open': {
          const opened = await context.newPage();
          await opened.goto(params.url, { waitUntil: 'domcontentloaded' });
          result = next++;
          pages.set(result, opened);
          break;
        }
        case 'close':
          await page.close();
          pages.delete(params.tab);
          break;
        case 'snapshot':
          result = await page.locator('body').ariaSnapshot();
          break;
        case 'fill':
          await page.getByRole('textbox', { name: params.name, exact: true }).fill(params.value);
          break;
        case 'click':
          await page.getByRole('button', { name: params.name, exact: true }).click();
          break;
        case 'screenshot':
          await page.screenshot({ path: params.path });
          break;
        default:
          throw new Error(`Unknown method ${method}`);
      }
      process.stdout.write(JSON.stringify({ id, result }) + '\n');
    } catch (error) {
      process.stdout.write(JSON.stringify({ id, error: String(error) }) + '\n');
    }
  }
  await browser.close();
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
