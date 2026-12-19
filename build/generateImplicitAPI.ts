import ccxt, { Dict, Exchange } from '../ts/ccxt.js';
import fs from 'fs';
import { writeFile, unlink } from 'fs/promises';
import log from 'ololog'

// ---------------------------------------------------------------------------
// Read declared Endpoint<Returns> shapes from describe().api leaves via the
// TypeScript compiler API (typescript6). Shapes are erased at runtime.
// ---------------------------------------------------------------------------
import ts from 'typescript6';
import path from 'path';
import { fileURLToPath } from 'url';

const HTTP_METHODS = [ 'get', 'post', 'put', 'delete', 'patch' ];

// the phantom carrying an endpoint's response shape as its type argument
const ENDPOINT_NAME = 'Endpoint';

// the repo root, resolved from this module rather than from the working
// directory: a cwd-relative lookup silently reads nothing when the generator is
// invoked from anywhere but the root, and emits 14k default signatures instead
const ROOT = path.join (path.dirname (fileURLToPath (import.meta.url)), '..');

type ReturnTypes = { [method: string]: string };

// TS literal in the eslint.config.mjs main style: single quotes, spaced brackets and braces.
const tsString = (s: string): string => (s.includes ("'") ? JSON.stringify (s) : "'" + JSON.stringify (s).slice (1, -1).replace (/\\"/g, '"') + "'");
const isFilledObject = (v: any): boolean => (v !== null && typeof v === 'object' && !Array.isArray (v) && Object.keys (v).length > 0);
const tsLiteral = (value: any): string => {
    if (Array.isArray (value)) {
        return value.length ? '[ ' + value.map (tsLiteral).join (', ') + ' ]' : '[]';
    }
    if (value !== null && typeof value === 'object') {
        const entries = Object.entries (value);
        if (!entries.length) {
            return '{}';
        }
        // object-curly-spacing objectsInObjects:false — no space before '}' when the last value is an object
        const close = isFilledObject (entries[entries.length - 1][1]) ? '}' : ' }';
        return '{ ' + entries.map (([ k, v ]) => tsString (k) + ': ' + tsLiteral (v)).join (', ') + close;
    }
    return (typeof value === 'string') ? tsString (value) : JSON.stringify (value);
};

const capitalize = (s: string): string => {
    return s.length ? (s.charAt (0).toUpperCase () + s.slice (1)) : s;
};

// the camelCase name generateImplicitAPI gives the method of one api leaf —
// must stay identical to the path building in generateImplicitMethodNames
function methodName (paths: string[], endpoint: string): string {
    const parts = paths.concat (endpoint.split (/[^a-zA-Z0-9]/)).filter ((p) => p.length > 0);
    const camel = parts.map (capitalize).join ('');
    return camel.charAt (0).toLowerCase () + camel.slice (1);
}

// literal text of an object-literal key, whatever quoting the source uses
function keyText (node: ts.PropertyAssignment): string {
    const name = node.name;
    if (ts.isStringLiteral (name) || ts.isNumericLiteral (name) || ts.isIdentifier (name)) {
        return name.text;
    }
    return '';
}

// true when the literal has an http-method key somewhere under it, which is what
// separates the api tree from same-named siblings such as urls.api
function hasHttpMethodKey (node: ts.ObjectLiteralExpression): boolean {
    for (const property of node.properties) {
        if (!ts.isPropertyAssignment (property)) {
            continue;
        }
        if (HTTP_METHODS.includes (keyText (property).toLowerCase ())) {
            return true;
        }
        const value = property.initializer;
        if (ts.isObjectLiteralExpression (value) && hasHttpMethodKey (value)) {
            return true;
        }
    }
    return false;
}

// the 'api' property of the object literal returned by describe()
function findApiObject (source: ts.SourceFile): ts.ObjectLiteralExpression | undefined {
    let found: ts.ObjectLiteralExpression | undefined = undefined;
    const visit = (node: ts.Node) => {
        if (found !== undefined) {
            return;
        }
        if (ts.isMethodDeclaration (node) && node.name.getText (source) === 'describe') {
            const inner = (n: ts.Node) => {
                if (found !== undefined) {
                    return;
                }
                if (ts.isPropertyAssignment (n) && keyText (n as ts.PropertyAssignment) === 'api') {
                    const value = (n as ts.PropertyAssignment).initializer;
                    if (ts.isObjectLiteralExpression (value) && hasHttpMethodKey (value)) {
                        found = value;
                        return;
                    }
                }
                ts.forEachChild (n, inner);
            };
            ts.forEachChild (node, inner);
            return;
        }
        ts.forEachChild (node, visit);
    };
    ts.forEachChild (source, visit);
    return found;
}

// the response shape asserted onto one api leaf, as the source spells the type:
// `{ 'cost': 1 } as Endpoint<Dict | List>` -> 'Dict | List'
function declaredShape (source: ts.SourceFile, leaf: ts.Expression): string | undefined {
    if (!ts.isAsExpression (leaf)) {
        return undefined;
    }
    const asType = leaf.type;
    if (!ts.isTypeReferenceNode (asType)) {
        return undefined;
    }
    if (asType.typeName.getText (source) !== ENDPOINT_NAME) {
        return undefined;
    }
    const args = asType.typeArguments;
    if (args === undefined || args.length !== 1) {
        return undefined;
    }
    // the type argument verbatim, so unions keep the spacing the author wrote
    return args[0].getText (source).replace (/\s+/g, ' ').trim ();
}

// A leaf that names Endpoint but which declaredShape could not read is a
// contributor mistake, not an undeclared endpoint: `satisfies Endpoint<T>`,
// a parenthesised or aliased assertion and an angle-bracket type assertion all
// type-check while carrying no shape this reader can see. Silently degrading
// them to the permissive default is exactly the failure the string tags had, so
// refuse instead of guessing.
function assertReadable (file: string, source: ts.SourceFile, leaf: ts.Expression) {
    if (!leaf.getText (source).includes (ENDPOINT_NAME)) {
        return;
    }
    const { line } = source.getLineAndCharacterOfPosition (leaf.getStart (source));
    throw new Error (
        file + ':' + (line + 1) + ' declares ' + ENDPOINT_NAME + ' in a form this reader cannot resolve. '
        + "An api leaf must spell its shape as `{ 'cost': 1 } as " + ENDPOINT_NAME + '<Dict>` — a plain `as` '
        + 'assertion of an unaliased, unqualified ' + ENDPOINT_NAME + ' with exactly one type argument.'
    );
}

function walkApi (file: string, source: ts.SourceFile, node: ts.ObjectLiteralExpression, paths: string[], out: ReturnTypes) {
    for (const property of node.properties) {
        if (!ts.isPropertyAssignment (property)) {
            continue;
        }
        const key = keyText (property);
        const value = property.initializer;
        if (HTTP_METHODS.includes (key.toLowerCase ())) {
            if (!ts.isObjectLiteralExpression (value)) {
                // 'get': [ 'a', 'b' ] — the bare array form carries no shape
                continue;
            }
            for (const leaf of value.properties) {
                if (!ts.isPropertyAssignment (leaf)) {
                    continue;
                }
                const shape = declaredShape (source, leaf.initializer);
                if (shape === undefined) {
                    assertReadable (file, source, leaf.initializer);
                    continue;
                }
                out[methodName (paths.concat ([ key ]), keyText (leaf))] = shape;
            }
        } else if (ts.isObjectLiteralExpression (value)) {
            walkApi (file, source, value, paths.concat ([ key ]), out);
        }
    }
}

const cache: { [path: string]: ReturnTypes } = {};

// every shape declared by the api tree of one exchange source file
function returnTypesOfFile (file: string): ReturnTypes {
    if (file in cache) {
        return cache[file];
    }
    const absolute = path.isAbsolute (file) ? file : path.join (ROOT, file);
    if (!fs.existsSync (absolute)) {
        throw new Error ('no such exchange source: ' + absolute);
    }
    const out: ReturnTypes = {};
    const text = fs.readFileSync (absolute, 'utf8');
    const source = ts.createSourceFile (absolute, text, ts.ScriptTarget.ES2020, true);
    const api = findApiObject (source);
    if (api !== undefined) {
        walkApi (file, source, api, [], out);
    }
    cache[file] = out;
    return out;
}

// true when a pro exchange's module imports the rest module of the same id,
// which is how a pro class that does not *extend* its rest twin still merges
// that twin's describe() into its own (pro/binanceus.ts: `new binanceusRest ()`)
function importsRestTwin (proFile: string, id: string): boolean {
    const absolute = path.isAbsolute (proFile) ? proFile : path.join (ROOT, proFile);
    if (!fs.existsSync (absolute)) {
        return false;
    }
    const source = ts.createSourceFile (absolute, fs.readFileSync (absolute, 'utf8'), ts.ScriptTarget.ES2020, true);
    for (const statement of source.statements) {
        if (!ts.isImportDeclaration (statement)) {
            continue;
        }
        const specifier = statement.moduleSpecifier;
        if (ts.isStringLiteral (specifier) && specifier.text === '../' + id + '.js') {
            return true;
        }
    }
    return false;
}

// The api tree an exchange exposes is the deep merge of describe() along its
// prototype chain, so the declarations are merged the same way: over the same
// files, in the same order deepExtend applied them (root-first, so a derived
// exchange overrides its parent). The caller resolves the file list from the
// live prototype chain — a name-based guess cannot tell a pro class from the
// rest class of the same name, and the two are not always the same chain.
function returnTypesOfFiles (files: string[]): ReturnTypes {
    const merged: ReturnTypes = {};
    for (const file of files) {
        Object.assign (merged, returnTypesOfFile (file));
    }
    return merged;
}


// const JS_PATH = './js/src/abstract/';
const TS_PATH = './ts/src/abstract/';
const RUST_PATH = './rust/ccxt-base/src/exchanges/'
const RUST_PREDICTION_PATH = './rust/ccxt-base/src/prediction/'
const IDEN = '    ';

// -------------------------------------------------------------------------
// Per-endpoint TypeScript return types.
//
// Decoded JSON is always exactly one of three shapes — an object (Dict), an
// array (List) or a bare scalar (string) — so each generated method is emitted
// as the single shape its endpoint actually answers with, rather than one
// blanket union for all ~14k of them.
//
// The shape of an endpoint is declared as a real TypeScript type on the api
// leaf that already carries its rate limit cost, in that exchange's describe(),
// which is the single source of truth:
//
//     'klines': { 'cost': 1 } as Endpoint<List>,
//
// `Endpoint<Returns>` is a phantom type (ts/src/base/types.ts): the
// assertion is erased at compile time, so the leaf the rate limiter sees is
// still exactly `{ 'cost': 1 }` — no key was added to it, in any language. The
// declaration is read here from the TypeScript source with the compiler API
// (the TypeScript compiler API reader below), never from the running object, so the shape is a
// checked type reference rather than a string tag: `List` is the same `List`
// the generated abstract file imports from base/types.js.
//
// A leaf with no assertion ('klines': 1, or a plain object leaf) declares no
// shape; those endpoints fall back to DEFAULT_RETURN_TYPE, which stays
// permissive for external callers without asserting a shape nobody proved.
//
// Verdicts were established from each exchange's official documentation
// (describe()['urls']['doc']) plus the call sites in ts/src/**; regenerate the
// abstract files after editing an api tree with:
//
//     npm run emitAPITs  (or: npx tsx build/generateImplicitAPI.ts --ts)

// what an endpoint returns when its api leaf declares no returnType
const DEFAULT_RETURN_TYPE = 'Dict | List';

// the named types the emitted `Promise<...>` may be built out of
const KNOWN_RETURN_TYPES = [ 'Dict', 'List' ];

// the TS type to write inside Promise<...> for one generated method
function typescriptReturnType (exchange: string, method: string): string {
    const declared = storedReturnTypes[exchange][method];
    return (declared === undefined) ? DEFAULT_RETURN_TYPE : declared;
}

// the named types the generated abstract file has to import from base/types.js
function typescriptImportedTypes (exchange: string): string[] {
    const imported: string[] = [];
    const methods = storedCamelCaseMethods[exchange] || [];
    for (const method of methods) {
        for (const name of typescriptReturnType (exchange, method).split (/[^A-Za-z]+/)) {
            if (KNOWN_RETURN_TYPES.includes (name) && !imported.includes (name)) {
                imported.push (name);
            }
        }
    }
    return imported;
}


// storedTypeScriptMethods[exchange][1] is the `import { ... } from base/types.js`
// line, left empty by createTypescriptHeader because the set of types an
// exchange needs is only known after generateImplicitMethodNames has filled
// storedCamelCaseMethods. tsconfig sets noUnusedLocals, so importing a type the
// file never mentions would fail the build.
function finalizeTypescriptImport (exchange: string) {
    const basePath = isPrediction ? '../../' : '../';
    const imported = typescriptImportedTypes (exchange);
    if (!imported.length) {
        storedTypeScriptMethods[exchange][1] = '';
        return;
    }
    storedTypeScriptMethods[exchange][1] = `import { ${imported.join (', ')} } from '${basePath}base/types.js';`;
}

let storedCamelCaseMethods: Dict = {};
let storedTypeScriptMethods: Dict = {};
let storedContext: Dict = {};
// exchange id -> camelCase method name -> the TypeScript type declared for that
// endpoint by the `as Endpoint<...>` assertion on its api leaf in describe()
let storedReturnTypes: Dict = {};
let storedRustMethods: Dict = {};
// exchange id -> name of the class it derives from ('Exchange' for a direct subclass).
let storedParents: Dict = {};
// pro id -> its pro parent, for pro classes that extend the parent's pro class rather
// than their own rest class: they get their endpoints from abstract/pro/<id>.ts
let storedDetachedPro: Dict = {};

// when true, we are generating the implicit APIs for the prediction-market
// exchanges (ts/src/prediction/) which live in their own namespace/subfolder
// in every language (ccxt.prediction, ccxt\prediction, ccxtprediction, ...)
let isPrediction = false;

function resetStoredMethods () {
    storedCamelCaseMethods = {};
    storedTypeScriptMethods = {};
    storedContext = {};
    storedReturnTypes = {};
    storedParents = {};
    storedDetachedPro = {};
}


const [,, ...args] = process.argv
const langKeys = {
    '--ts': false,
    '--js': false,
    '--rust': false,
}

function isHttpMethod(method: string): boolean {
    return ['get', 'post', 'put', 'delete', 'patch'].includes (method);
}

// -------------------------------------------------------------------------
// The source files whose describe() built the api tree of one instance, in the
// order deepExtend applied them (root first, so a derived exchange overrides
// its parent). Resolved from the live prototype chain rather than from the
// exchange id, because the two do not always agree: pro/kucoinfutures extends
// pro/kucoin, so ts/src/kucoinfutures.ts never contributes to it, while
// pro/binanceus extends pro/binance yet still merges ts/src/binanceus.ts by
// constructing its rest twin. Guessing either way from the name alone would
// read a file the runtime never merged, or miss one it did.
function describeSourceFiles (instance: any, restContainer: Dict, proContainer: Dict): string[] {
    const restDir = isPrediction ? 'ts/src/prediction/' : 'ts/src/';
    const proDir = isPrediction ? 'ts/src/pro/prediction/' : 'ts/src/pro/';
    // the chain child-first, each link tagged with the namespace it came from
    const chain: { 'id': string; 'pro': boolean }[] = [];
    let ctor = instance.constructor;
    while (ctor !== undefined && ctor !== null && ctor.name && ctor.name !== 'Exchange' && ctor.name !== 'BaseExchange' && ctor.name !== 'PredictionExchange') {
        const id = ctor.name;
        chain.push ({ 'id': id, 'pro': proContainer[id] === ctor });
        ctor = Object.getPrototypeOf (ctor);
    }
    const files: string[] = [];
    for (let i = chain.length - 1; i >= 0; i--) {
        const link = chain[i];
        if (!link['pro']) {
            files.push (restDir + link['id'] + '.ts');
            continue;
        }
        const proFile = proDir + link['id'] + '.ts';
        // a pro class that merges its rest twin without extending it brings that
        // twin's whole rest chain in ahead of the ws describes, exactly as its
        // deepExtend (restDescribe, parentWsDescribe) does
        const twin = restContainer[link['id']];
        const inChain = chain.some ((other) => !other['pro'] && other['id'] === link['id']);
        if (twin !== undefined && !inChain && importsRestTwin (proFile, link['id'])) {
            const twinFiles: string[] = [];
            let twinCtor = twin;
            while (twinCtor !== undefined && twinCtor !== null && twinCtor.name && twinCtor.name !== 'Exchange' && twinCtor.name !== 'BaseExchange' && twinCtor.name !== 'PredictionExchange') {
                twinFiles.unshift (restDir + twinCtor.name + '.ts');
                twinCtor = Object.getPrototypeOf (twinCtor);
            }
            for (const file of twinFiles) {
                if (!files.includes (file)) {
                    files.splice (firstProIndex (files, proDir), 0, file);
                }
            }
        }
        files.push (proFile);
    }
    return files;
}

// where the ws describes start, so a rest chain merged by a pro class is
// inserted ahead of all of them and behind every rest file already collected
function firstProIndex (files: string[], proDir: string): number {
    for (let i = 0; i < files.length; i++) {
        if (files[i].startsWith (proDir)) {
            return i;
        }
    }
    return files.length;
}
//-------------------------------------------------------------------------

//-------------------------------------------------------------------------

function lowercaseFirstLetter(string: string): string {
    return string.charAt(0).toLowerCase() + string.slice(1);
}

//-------------------------------------------------------------------------

function getPreamble () {
    return [
        "// -------------------------------------------------------------------------------",
        "",
        "// PLEASE DO NOT EDIT THIS FILE, IT IS GENERATED AND WILL BE OVERWRITTEN:",
        "// https://github.com/ccxt/ccxt/blob/master/CONTRIBUTING.md#how-to-contribute-code",
        "",
        "// -------------------------------------------------------------------------------",
        "",
    ].join ("\n")
}

//-------------------------------------------------------------------------

function generateImplicitMethodNames(id: string, api: string, paths: string[] = []){
    const keys = Object.keys(api);
    for (const key of keys){
        let value = api[key];
        let endpoints: string[] = []
        if (isHttpMethod(key)){
            if (value && !Array.isArray(value)) {
                endpoints = Object.keys(value)
            } else {
                if  (Array.isArray(value)) {
                    endpoints = [];
                    for (const item of value){
                        if (Array.isArray(item)) {
                            endpoints.push(item[0])
                        } else {
                            endpoints.push(item)
                        }
                    }
                }
            }
            for (const endpoint of endpoints){
                const pattern = /[^a-zA-Z0-9]/g;
                const result = paths.concat (key).concat (endpoint.split (pattern)).filter(r => r.length > 0);
                let camelCasePath = result.map(capitalize).join('');
                camelCasePath = lowercaseFirstLetter(camelCasePath);
                let config: {} | undefined = undefined
                if (Array.isArray (value)) {
                    config = {}
                } else {
                    config = value[endpoint]
                    if (typeof config === 'number') {
                        config = { 'cost': config }
                    }
                }
                storedCamelCaseMethods[id].push (camelCasePath)
                // Nothing has to be stripped from the config here: the response
                // shape is declared as an erased type assertion on the api leaf
                // (`{ 'cost': 1 } as Endpoint<List>`), so it never becomes a
                // key of the runtime object and cannot reach the rate limiter in
                // any language. It is read straight from the TypeScript source
                // by populateImplicitMethods, into storedReturnTypes.
                storedContext[id].push ({
                    endpoint,
                    paths,
                    tsPath: tsLiteral (paths),
                    tsConfig: tsLiteral (config),
                    method: key.toUpperCase (),
                })
            }
        } else {
            generateImplicitMethodNames(id, value, paths.concat([ key ]))
        }
    }
}

//-------------------------------------------------------------------------

function createImplicitMethodsTs(){
    const exchanges = Object.keys(storedCamelCaseMethods);
    for (const index in exchanges) {
        const exchange = exchanges[index];
        const camelCaseMethods = storedCamelCaseMethods[exchange];

        const inherited = typescriptInheritedNames (exchange);
        // lines-between-class-members: one blank line between generated methods
        const typeScriptMethods = [ camelCaseMethods.map ((method, i) => typescriptMethod (exchange, method, storedContext[exchange][i], inherited)).join ('\n\n') ];
        typeScriptMethods.push ('}', '')
        const footer = storedTypeScriptMethods[exchange].pop ()
        storedTypeScriptMethods[exchange] = storedTypeScriptMethods[exchange].concat (typeScriptMethods).concat ([ footer ])
        finalizeTypescriptImport (exchange)
    }
}

// the camelCase name users call an endpoint by; the snake_case alias is attached at runtime
function typescriptMethodName (context: Dict): string {
    const cap = (x: string) => x.charAt (0).toUpperCase () + x.slice (1);
    const paths: string[] = context.paths;
    const lower = context.method.toLowerCase ();
    const splitPath = context.endpoint.trim ().split (/[^a-zA-Z0-9]/);
    const camel = [ paths[0] ].concat (paths.slice (1).map (cap)).join ('') + cap (lower) + cap (splitPath.map (cap).join (''));
    return camel;
}

// every endpoint name the parent's generated abstract already defines
function typescriptInheritedNames (exchange: string): Set<string> {
    const parent = storedParents[exchange];
    const names = new Set<string> ();
    for (const context of storedContext[parent] || []) {
        names.add (typescriptMethodName (context));
    }
    return names;
}

// one implicit endpoint as a real method of the abstract class
function typescriptMethod (exchange: string, method: string, context: Dict, inherited: Set<string>): string {
    const returnType = typescriptReturnType (exchange, method);
    const call = `return this.request (${tsString (context.endpoint.trim ())}, ${context.tsPath}, '${context.method}', params, ${context.tsConfig});`;
    const name = typescriptMethodName (context);
    return [
        `${IDEN}${inherited.has (name) ? 'override ' : ''}${name} (params = {}): Promise<${returnType}> {`,
        `${IDEN}${IDEN}${call}`,
        `${IDEN}}`,
    ].join ('\n')
}

//-------------------------------------------------------------------------

// Mirror of `build/rustTranspiler.ts::toSnakeCase` so the names we emit
// match the keys the rust transpiler registers in the implicit-api
// dispatch table (e.g. `sapiGetCopyTradingFuturesUserStatus` →
// `sapi_get_copy_trading_futures_user_status`, NOT the dumber
// `sapi_get_copytrading_futures_userstatus` we'd get from lowercasing entire segments).
function toRustSnakeCase (s: string): string {
    return s
        .replace (/([A-Z]+)([A-Z][a-z])/g, '$1_$2')
        .replace (/([a-z\d])([A-Z])/g, '$1_$2')
        .toLowerCase ();
}

function createImplicitMethodsRust(){
    const exchanges = Object.keys(storedCamelCaseMethods);
    for (const index in exchanges) {
        const exchange = exchanges[index];
        const camelNames = storedCamelCaseMethods[exchange];
        const seen = new Set<string>();
        const methods = camelNames.flatMap((camel: string) => {
            const snake = toRustSnakeCase(camel);
            // Two endpoints can collide on snake (e.g. `apiGetX` vs
            // `apigetX`). Keep the first; downstream calls still resolve
            // either way via the dispatch table.
            if (seen.has(snake)) return [];
            seen.add(snake);
            return [[
                `${IDEN}/// Auto-generated wrapper for the \`${camel}\` implicit endpoint.`,
                `${IDEN}pub async fn ${snake}(&mut self, optional_args: &[Value]) -> Value {`,
                `${IDEN}${IDEN}self.call_method(Value::Str("${snake}".into()), optional_args).await`,
                `${IDEN}}`,
                ``,
            ].join('\n')];
        });
        storedRustMethods[exchange] = storedRustMethods[exchange].concat(methods);
        // Close the `impl <Core>` block opened in createRustHeader.
        storedRustMethods[exchange].push('}');
    }
}

async function editFiles (path: string, methods: Dict, extension: string) {
    const exchanges = Object.keys (storedCamelCaseMethods);
    fs.mkdirSync (path, { recursive: true });
    const files = exchanges.map (ex => path + ex + extension)
    await Promise.all (files.map ((path, idx) => writeFile (path, methods[exchanges[idx]].join ('\n') + '\n')))
    // await unlinkFiles (path, extension)
}

// the same endpoints, layered over the pro parent for the pro classes in storedDetachedPro
async function editDetachedProFilesTs () {
    const ids = Object.keys (storedDetachedPro);
    fs.mkdirSync (TS_PATH + 'pro/', { recursive: true });
    await Promise.all (ids.map ((id) => {
        const parent = storedDetachedPro[id];
        const lines = storedTypeScriptMethods[id].map ((line: string) => line
            .replace (`import _${parent} from '../${parent}.js';`, `import _${parent} from '../../pro/${parent}.js';`)
            .replace (`from '../base/types.js';`, `from '../../base/types.js';`));
        return writeFile (TS_PATH + 'pro/' + id + '.ts', lines.join ('\n') + '\n');
    }));
}

async function unlinkFiles (path: string, extension: string) {
    const exchanges = Object.keys (storedCamelCaseMethods);
    const abstract = fs.readdirSync (path)
    const ext = new RegExp (extension + '$')
    await Promise.all (abstract.filter (file => file !== '__init__.py' && file.match (ext) && !exchanges.includes (file.replace (ext, ''))).map (basename => unlink (path + basename)))
}

// -------------------------------------------------------------------------

async function editAPIFilesRust(basePath = RUST_PATH){
    const exchanges = Object.keys(storedCamelCaseMethods);
    const files = exchanges.map(ex => basePath + ex + '_api.rs');
    await Promise.all(files.map((path, idx) => writeFile(path, storedRustMethods[exchanges[idx]].join ('\n') + '\n')))
}

function createTypescriptHeader(instance: Exchange, parent: string){
    const exchange = instance.id;
    const basePath = isPrediction ? '../../' : '../';
    // the import list depends on which return types this exchange's methods
    // resolve to, and the method names are only known once
    // generateImplicitMethodNames has run — filled in by finalizeTypescriptImport
    const importType = '';
    let importParent: string;
    if (parent === 'Exchange') {
        // prediction-market exchanges extend PredictionExchange (which itself extends Exchange);
        // the abstract class is still named "Exchange" so `import Exchange from abstract` works
        importParent = isPrediction ?
            `import { default as _Exchange } from '${basePath}base/PredictionExchange.js';` :
            `import { Exchange as _Exchange } from '${basePath}base/Exchange.js';`
    } else {
        importParent = `import _${parent} from '${basePath}${parent}.js';`
    }
    const typescriptHeader = `abstract class ${parent} extends _${parent} {`
    const typescriptFooter = `export default ${parent};` // hotswap later
    storedTypeScriptMethods[exchange] = [ getPreamble (), importType, importParent, '', typescriptHeader, typescriptFooter ];
}

function createRustHeader(exchange: Exchange, parent: string){
    // Two-line preamble + import block. Each Rust api file lives next to
    // its `<id>.rs` sibling and adds `impl <CapitalizedId>Core` methods.
    const id = exchange.id;
    const coreName = capitalize(id) + 'Core';
    const header = [
        getPreamble(),
        '#![allow(non_snake_case, unused, dead_code, clippy::all)]',
        '',
        'use crate::Value;',
        `use super::${id}::${coreName};`,
        // call_method (the implicit-API dispatcher) is an ExchangeRuntime trait
        // method now (review #1: static dispatch); bring the trait into scope.
        'use crate::exchange::ExchangeRuntime;',
        '',
        `impl ${coreName} {`,
    ].join('\n');
    storedRustMethods[id] = [ header ];
}

// -------------------------------------------------------------------------

function populateImplicitMethods(exchanges: string[]) {
    const container = isPrediction ? (ccxt as any).prediction : ccxt;
    // prediction exchanges merge REST + WS into one class (no separate prediction.pro),
    // so their WS api (if any) is already on the REST instance
    const proContainer = isPrediction ? ((ccxt as any).prediction.pro || {}) : ccxt.pro;
    for (const index in exchanges) {
        const exchange = exchanges[index];
        const exchangeClass = container[exchange]
        // Skip ids listed in exchanges.json that the ccxt module no longer
        // exports (delisted/renamed upstream, e.g. ascendex/coinmetro/oxfun).
        // Their existing generated api files are left untouched rather than
        // crashing the whole run on `new undefined()`.
        if (typeof exchangeClass !== 'function') {
            continue;
        }
        const instance = new exchangeClass();
        let api = instance.api
        let describing: any = instance;
        if (exchange in proContainer) {
            const proInstance = new proContainer[exchange] ()
            api = proInstance.api
            describing = proInstance;
            const proParent = Object.getPrototypeOf (proContainer[exchange]);
            if (!(proContainer[exchange].prototype instanceof exchangeClass) && proParent.name !== 'Exchange') {
                storedDetachedPro[exchange] = proParent.name;
            }
        }
        const parent = Object.getPrototypeOf (Object.getPrototypeOf(instance)).constructor.name
        createTypescriptHeader(instance, parent);
        storedParents[instance.id] = parent;
        createRustHeader(instance, parent);

        storedCamelCaseMethods[exchange] = []
        storedContext[exchange] = []
        // The api tree this instance exposes is the deep merge of describe()
        // along its prototype chain, so the declared shapes are merged the same
        // way — over the same files, in the same order — read from the
        // TypeScript sources those describe()s live in, because a type
        // assertion leaves no runtime trace to read off the object.
        storedReturnTypes[exchange] = returnTypesOfFiles (describeSourceFiles (describing, container, proContainer))

        generateImplicitMethodNames (exchange, api)
    }

}

//-------------------------------------------------------------------------

function readOptions() {
    for (const arg of args) {
        if (arg in langKeys) {
            langKeys[arg] = true;
        }
    }
}

//-------------------------------------------------------------------------

async function generateImplicitAPIs (exchanges: string[], shouldGenerateAll: boolean, subdir = '') {

    log.bright.cyan ('Exporting TypeScript implicit api methods', subdir ? ('(' + subdir + ')') : '')
    populateImplicitMethods(exchanges); // common step for all languages

    // Rust checks its stubs against the TypeScript abstract.
    const typedPort = langKeys['--rust'];
    if (shouldGenerateAll || langKeys['--ts'] || typedPort) {
        createImplicitMethodsTs ()
        await editFiles (TS_PATH + subdir, storedTypeScriptMethods, '.ts');
        await editDetachedProFilesTs ();
        log.bright.cyan ('TypeScript implicit api methods completed!')

    }

}

async function main() {
    readOptions();
    const shouldGenerateAll = args.length === 0;

    // const exchanges = ccxt.exchanges;

    const allExchanges = JSON.parse (fs.readFileSync("./exchanges.json", "utf8"));
    // const exchanges = ['gate', 'gateio'];

    await generateImplicitAPIs (allExchanges.ids, shouldGenerateAll);

    const wantRust = shouldGenerateAll || langKeys['--rust'];
    // Rust `_api.rs` files are emitted per-pass (before the prediction pass
    // resets storedCamelCaseMethods), so the main exchanges write to
    // exchanges/ and prediction venues to prediction/.
    if (wantRust) {
        createImplicitMethodsRust()
        await editAPIFilesRust(RUST_PATH)
    }

    // second pass: prediction-market exchanges → abstract/prediction/ subfolders
    const predictionIds = allExchanges.prediction || [];
    if (predictionIds.length) {
        resetStoredMethods ();
        isPrediction = true;
        await generateImplicitAPIs (predictionIds, shouldGenerateAll, 'prediction/');
        if (wantRust) {
            createImplicitMethodsRust()
            await editAPIFilesRust(RUST_PREDICTION_PATH)
        }
        isPrediction = false;
    }

    if (wantRust) {
        log.bright.cyan ('Rust implicit api methods completed!')
    }

    // await unlinkFiles (JS_PATH, '.js')
    // await unlinkFiles (JS_PATH, '.d.ts')
}

main()
