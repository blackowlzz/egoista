// Dumps every exported zod schema of a contracts entrypoint as one JSON Schema document.
// usage: tsx gen/dump.ts <entry.ts> <out.json>
import { writeFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { z } from 'zod'

const [entry, out] = process.argv.slice(2)
const mod = await import(pathToFileURL(resolve(entry)).href)
const reg = z.registry<{ id: string }>()
let n = 0
for (const [k, v] of Object.entries(mod)) {
  if (!k.endsWith('Schema') || !(v instanceof z.ZodType)) continue
  const id = k.replace(/Schema$/, '')
  if (reg._idmap?.has(id)) continue
  try { reg.add(v as z.ZodType, { id }); n++ } catch { /* already registered under another id */ }
}
const json = z.toJSONSchema(reg, { unrepresentable: 'any', io: 'input', cycles: 'ref', reused: 'ref' })
const defs = (json as any).schemas as Record<string, any>
const shared = defs.__shared?.$defs ?? {}
delete defs.__shared
for (const [k, v] of Object.entries(shared)) defs[`Shared_${k}`] = v
for (const d of Object.values(defs)) delete d.$schema
// typify names an inline enum after "<Struct><Field>"; hoist the ones that collide with a real schema.
{
  const st = defs.PullRequestReview?.properties?.state
  if (st?.enum) {
    defs.PullRequestSubmittedReviewState = st
    defs.PullRequestReview.properties.state = { $ref: 'PullRequestSubmittedReviewState' }
  }
}
const text = JSON.stringify({ $schema: 'https://json-schema.org/draft/2020-12/schema', $defs: defs }).replace(/"\$ref":"__shared#\/\$defs\/([A-Za-z0-9_]+)"/g, '"$ref":"#/$defs/Shared_$1"').replace(/"\$ref":"([A-Za-z0-9_]+)"/g, '"$ref":"#/$defs/$1"')
writeFileSync(out, text)
console.log(`${n} schemas -> ${out} (${Object.keys(defs).length} defs)`)
