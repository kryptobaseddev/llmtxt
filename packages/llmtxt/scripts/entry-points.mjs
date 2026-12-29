// Exercise package self-references in clean Node processes, including CommonJS requires.
import { execFileSync } from 'node:child_process';
import { registerHooks } from 'node:module';
import { fileURLToPath } from 'node:url';
import manifest from '../package.json' with { type: 'json' };

const [, script, mode, name] = process.argv;
if (mode === 'time') {
  const start = performance.now();
  await import(name);
  console.log(performance.now() - start);
} else if (mode === 'graph') {
  const urls = new Set();
  registerHooks({
    load(url, context, next) {
      const mod = next(url, context);
      urls.add(url);
      return mod;
    },
  });
  await import(name);
  const files = [...urls].filter(url => url.startsWith('file:')).map(url => fileURLToPath(url));
  const deps = new Set(files.map(file => file.split('/node_modules/').at(-1))
    .filter(file => !file.startsWith('/')).map(file => file.match(/^(?:@[^/]+\/)?[^/]+/)[0]));
  const builtins = [...urls].filter(url => url.startsWith('node:'));
  const core = files.some(file => file.endsWith('/wasm/llmtxt_core.js'));
  const crdt = files.some(file => /\/dist\/crdt(?:-primitives)?\.js$/.test(file));
  console.log(JSON.stringify({ count: files.length, deps: [...deps].sort(), builtins, core, crdt }));
} else {
  console.log('Node', process.version, process.platform, process.arch);
  for (const key of Object.keys(manifest.exports)) {
    const specifier = manifest.name + key.slice(1);
    const run = arg => JSON.parse(execFileSync(process.execPath, [script, arg, specifier], { encoding: 'utf8' }));
    const graph = run('graph');
    const ms = [run('time'), run('time'), run('time')].sort((a, b) => a - b)[1];
    console.log('entry', specifier, ms.toFixed(2), JSON.stringify(graph));
  }
}
