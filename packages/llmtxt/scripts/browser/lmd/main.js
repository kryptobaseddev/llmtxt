import { bodyHashHex } from 'llmtxt/identity';
import { init, scan } from 'llmtxt/lmd/web';
import wasmUrl from 'llmtxt/lmd/web.wasm?url';

const source = '# Title\n\nSee [[other]].';
await init(wasmUrl);
document.querySelector('output').value = JSON.stringify({
  digest: await bodyHashHex(source),
  references: scan(source).references.length,
});
