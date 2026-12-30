// Check the types behind the stable barrels, including named and namespace re-exports.
import { resolve } from 'node:path';
import ts from 'typescript';

const [base, head, ...entries] = process.argv.slice(2);
if (!entries.length) throw new Error('Expected base and head declaration directories and stable entries');
const options = {
  module: ts.ModuleKind.ESNext,
  moduleResolution: ts.ModuleResolutionKind.Bundler,
  target: ts.ScriptTarget.ES2022,
  strict: true, skipLibCheck: true,
};
const host = ts.createCompilerHost(options);
const read = host.readFile;
const roots = [base, head].map(dir => resolve(dir));
host.readFile = file => {
  const text = read(file);
  if (!text || !file.endsWith('.d.ts') || !roots.some(dir => file.startsWith(dir + '/'))) return text;
  // A private member makes two independent builds of the same class nominally incompatible.
  let source = text.replace(/^ +(?:private (?!constructor\b)|#private;).*$/gm, '');
  // Bind type parameters in signatures so the checker can relate the two
  // builds' independent T symbols, even when there is no default argument.
  const fileNode = ts.createSourceFile(file, source, options.target);
  for (const node of fileNode.statements) {
    if (!node.typeParameters || !node.name || ts.isFunctionDeclaration(node)) continue;
    const params = node.typeParameters.map(p => p.getText(fileNode)).join(',');
    const args = node.typeParameters.map(p => p.name.text).join(',');
    const type = node.name.text + '<' + args + '>';
    source += '\nexport declare function stableCompare_' + node.name.text + '<' + params + '>(x:' + type + '):' + type + ';';
  }
  return source;
};
const program = ts.createProgram(roots.flatMap(dir => entries.map(entry => resolve(dir, entry))), options, host);
const checker = program.getTypeChecker();
const unwrap = symbol => symbol.flags & ts.SymbolFlags.Alias ? checker.getAliasedSymbol(symbol) : symbol;
function surface(dir, entry) {
  const file = program.getSourceFile(resolve(dir, entry));
  if (!file?.symbol) throw new Error('Missing stable declaration ' + resolve(dir, entry));
  // The value type of a namespace omits its type-only exports (e.g. local.schema.Document).
  const exports = new Map();
  const visiting = new Set();
  function collect(module, prefix) {
    if (visiting.has(module)) return;
    visiting.add(module);
    for (const member of checker.getExportsOfModule(module)) {
      const symbol = unwrap(member);
      const name = prefix + member.name;
      exports.set(name, symbol);
      if (symbol.flags & ts.SymbolFlags.Module) collect(symbol, name + '.');
    }
    visiting.delete(module);
  }
  collect(file.symbol, '');
  return exports;
}

function equivalent(a, b) {
  return (a.flags & ts.TypeFlags.Any) === (b.flags & ts.TypeFlags.Any)
    && checker.isTypeAssignableTo(a, b) && checker.isTypeAssignableTo(b, a);
}

function declared(symbol) {
  const file = symbol.declarations[0].getSourceFile();
  const generic = file.symbol?.exports?.get('stableCompare_' + symbol.name);
  return generic ? checker.getTypeOfSymbol(generic) : checker.getDeclaredTypeOfSymbol(symbol);
}

for (const entry of entries) {
  const before = surface(roots[0], entry);
  const after = surface(roots[1], entry);
  for (const [name, a] of before) {
    const b = after.get(name);
    const same = b && a.declarations && b.declarations
      && (!(a.flags & ts.SymbolFlags.Value) || (b.flags & ts.SymbolFlags.Value)
        && equivalent(checker.getTypeOfSymbol(a), checker.getTypeOfSymbol(b)))
      && (!(a.flags & ts.SymbolFlags.Type) || (b.flags & ts.SymbolFlags.Type)
        && equivalent(declared(a), declared(b)));
    if (!same) {
      console.error('Changed resolved export', entry, name);
      process.exitCode = 1;
    }
  }
  console.log('Checked', before.size, 'resolved exports in', entry);
}
