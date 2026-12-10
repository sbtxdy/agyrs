import esbuild from 'esbuild';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const uiDir = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(uiDir, '..');
const assetsDir = path.join(repoRoot, 'crates', 'agyrs-app', 'assets');
fs.mkdirSync(assetsDir, { recursive: true });

const cssPath = path.join(uiDir, 'src', 'styles.css');
const rawCss = fs.readFileSync(cssPath, 'utf8');
const cssResult = await esbuild.transform(rawCss, {
  loader: 'css',
  minify: true,
});
const minCss = cssResult.code.trim();

const entries = [
  { name: 'workbench', title: 'agyrs Workbench', entry: 'src/workbench.ts', out: 'workbench.html' },
  { name: 'inline-card', title: 'agyrs Preview', entry: 'src/inline-card.ts', out: 'inline-card.html' },
];

let totalBytes = 0;

for (const item of entries) {
  const result = await esbuild.build({
    entryPoints: [path.join(uiDir, item.entry)],
    bundle: true,
    minify: true,
    treeShaking: true,
    legalComments: 'none',
    write: false,
    format: 'iife',
    platform: 'browser',
    target: 'es2022',
    define: {
      'process.env.NODE_ENV': '"production"',
    },
  });
  const jsCode = result.outputFiles[0].text.replace(/<\/script>/gi, '<\\/script>');
  const safeCss = minCss.replace(/<\/style>/gi, '<\\/style>');
  const html = `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>${item.title}</title>
<style>${safeCss}</style>
</head>
<body>
<div id="app"></div>
<script>${jsCode}</script>
</body>
</html>
`;
  if (/<script\s+src=/i.test(html) || /<link\s+[^>]*href=/i.test(html)) {
    throw new Error(`External script/link detected in ${item.out}; MCP Apps require zero external links.`);
  }
  const outPath = path.join(assetsDir, item.out);
  fs.writeFileSync(outPath, html, 'utf8');
  const bytes = Buffer.byteLength(html, 'utf8');
  totalBytes += bytes;
  console.log(`Built ${path.relative(repoRoot, outPath)} (${(bytes / 1024).toFixed(1)} KiB)`);
}

if (totalBytes > 2 * 1024 * 1024) {
  throw new Error(`Total UI bundle size ${totalBytes} exceeds 2 MiB budget.`);
}
console.log(`Total MCP Apps HTML assets: ${(totalBytes / 1024).toFixed(1)} KiB`);
