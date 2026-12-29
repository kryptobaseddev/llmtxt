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
  return text.replace(/^ +(?:private (?!constructor\b)|#private;).*$/gm, '');
};
const program = ts.createProgram(roots.flatMap(dir => entries.map(entry => resolve(dir, entry))), options, host);
const checker = program.getTypeChecker();
const unwrap = symbol => symbol.flags & ts.SymbolFlags.Alias ? checker.getAliasedSymbol(symbol) : symbol;
function surface(dir, entry) {
  const file = program.getSourceFile(resolve(dir, entry));
  if (!file?.symbol) throw new Error('Missing stable declaration ' + resolve(dir, entry));
  return new Map(checker.getExportsOfModule(file.symbol).map(symbol => [symbol.name, unwrap(symbol)]));
}

function equivalent(a, b) {
  return (a.flags & ts.TypeFlags.Any) === (b.flags & ts.TypeFlags.Any)
    && checker.isTypeAssignableTo(a, b) && checker.isTypeAssignableTo(b, a);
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
        && equivalent(checker.getDeclaredTypeOfSymbol(a), checker.getDeclaredTypeOfSymbol(b)));
    if (!same) {
      console.error('Changed resolved export', entry, name);
      process.exitCode = 1;
    }
  }
  console.log('Checked', before.size, 'resolved exports in', entry);
}
