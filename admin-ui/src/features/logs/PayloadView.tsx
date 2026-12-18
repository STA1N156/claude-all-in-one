import { useMemo, useState } from 'react'
import ReactMarkdown, { type Components } from 'react-markdown'
import remarkGfm from 'remark-gfm'

import { Badge } from '@/components/ui/badge'
import { cn } from '@/lib/utils'

import { useLogBlob } from './hooks'
import type { LogBlob } from './types'

/** 渲染媒体所需:所属日志 id(可选,非日志视图如拦截审核不带 id) + 本条引用的 blob 元数据(按 hash)。 */
interface BlobSource {
  logId?: number
  map: Map<string, LogBlob>
}

/** 报文展示模式:格式化(解析成对话 + Markdown 渲染) / 原始(美化 JSON)。 */
export type PayloadMode = 'formatted' | 'raw'

/** 单个 text block 超此长度不跑 Markdown,改纯文本 <pre>——防不可信超大正文卡死详情页主线程。 */
const MAX_MARKDOWN_CHARS = 20_000

// ── Markdown 渲染 ───────────────────────────────────────────────────────────
// react-markdown 默认**不**渲染原始 HTML(未引入 rehype-raw),且默认 urlTransform 拦截
// javascript: 等危险协议,故日志内容无 XSS 风险。无 typography 插件,关键元素手配 tailwind 类。
const MD_COMPONENTS: Components = {
  p: ({ children }) => <p className="my-1.5 first:mt-0 last:mb-0">{children}</p>,
  a: ({ children, href }) => (
    <a href={href} target="_blank" rel="noreferrer" className="text-acid underline underline-offset-2">
      {children}
    </a>
  ),
  ul: ({ children }) => <ul className="my-1.5 list-disc pl-5">{children}</ul>,
  ol: ({ children }) => <ol className="my-1.5 list-decimal pl-5">{children}</ol>,
  li: ({ children }) => <li className="my-0.5">{children}</li>,
  h1: ({ children }) => <h1 className="mt-3 mb-1.5 text-base font-bold">{children}</h1>,
  h2: ({ children }) => <h2 className="mt-3 mb-1.5 text-sm font-bold">{children}</h2>,
  h3: ({ children }) => <h3 className="mt-2 mb-1 text-sm font-semibold">{children}</h3>,
  blockquote: ({ children }) => (
    <blockquote className="my-2 border-l-2 border-border pl-3 text-muted-foreground">{children}</blockquote>
  ),
  pre: ({ children }) => (
    <pre className="my-2 overflow-auto rounded-xl bg-ink/90 p-3 text-xs leading-relaxed text-white/90">
      {children}
    </pre>
  ),
  code: ({ className, children }) => {
    const isBlock = /language-/.test(className ?? '') || String(children).includes('\n')
    if (isBlock) {
      return <code className={cn('font-mono text-xs', className)}>{children}</code>
    }
    return (
      <code className="rounded bg-black/10 px-1 py-0.5 font-mono text-[0.85em] dark:bg-white/10">
        {children}
      </code>
    )
  },
  // 日志正文为不可信客户输入:不加载其中 Markdown 图片的远程 URL(防追踪像素/SSRF),
  // 只显示占位 + alt 文本。(用户上传的真实图片走 blob 通道单独渲染,见 MediaView。)
  img: ({ alt }) => (
    <span className="text-xs italic text-muted-foreground">[图片{alt ? `: ${alt}` : ''}]</span>
  ),
  table: ({ children }) => (
    <div className="my-2 overflow-auto">
      <table className="w-full border-collapse text-xs">{children}</table>
    </div>
  ),
  th: ({ children }) => <th className="border border-border px-2 py-1 text-left font-semibold">{children}</th>,
  td: ({ children }) => <td className="border border-border px-2 py-1">{children}</td>,
}

function Markdown({ children }: { children: string }) {
  // 超大正文不跑 Markdown 解析/建树:直接纯文本展示,避免主线程卡死(审查 Skeptic#5)。
  if (children.length > MAX_MARKDOWN_CHARS) {
    return (
      <pre className="overflow-auto rounded-xl bg-black/5 p-3 text-xs leading-relaxed whitespace-pre-wrap break-words dark:bg-white/5">
        {children}
      </pre>
    )
  }
  return (
    <div className="text-sm leading-relaxed break-words">
      <ReactMarkdown remarkPlugins={[remarkGfm]} components={MD_COMPONENTS}>
        {children}
      </ReactMarkdown>
    </div>
  )
}

// ── 归一化的对话模型 ─────────────────────────────────────────────────────────
type Block =
  | { kind: 'text'; text: string }
  | { kind: 'thinking'; text: string }
  | { kind: 'tool_use'; name: string; input: unknown; id?: string }
  | { kind: 'tool_result'; id?: string; text: string; isError?: boolean }
  | { kind: 'media'; hash?: string; mediaType: string; label: string }

interface Turn {
  role: string
  blocks: Block[]
}

interface Conversation {
  meta: { label: string; value: string }[]
  turns: Turn[]
}

function asText(v: unknown): string {
  if (typeof v === 'string') return v
  if (v == null) return ''
  return JSON.stringify(v, null, 2)
}

/** 若字符串是 `blob:<hash>` 媒体引用,返回 hash,否则 null。 */
function blobHashOf(v: unknown): string | null {
  return typeof v === 'string' && v.startsWith('blob:') ? v.slice(5) : null
}

/** 把 Anthropic content(string | block[])里的 tool_result 内容拍平成纯文本。 */
function flattenToolResultContent(content: unknown): string {
  if (typeof content === 'string') return content
  if (Array.isArray(content)) {
    return content
      .map((c) => {
        if (c && typeof c === 'object' && 'text' in c) return asText((c as { text: unknown }).text)
        if (c && typeof c === 'object' && (c as { type?: string }).type === 'image') return '[图片]'
        return asText(c)
      })
      .join('\n')
  }
  return asText(content)
}

/** image/document 块 → media Block(带 blob hash 与 media_type,供 MediaView 渲染)。 */
function mediaBlockFromAnthropic(b: Record<string, unknown>): Block {
  const source = (b.source ?? {}) as Record<string, unknown>
  const hash = blobHashOf(source.data) ?? undefined
  const mediaType = asText(source.media_type)
  const label = b.type === 'document' ? '文档' : '图片'
  return { kind: 'media', hash, mediaType, label }
}

/** Anthropic content 块 → 归一化 blocks。 */
function anthropicBlocks(content: unknown): Block[] {
  if (typeof content === 'string') return [{ kind: 'text', text: content }]
  if (!Array.isArray(content)) return [{ kind: 'text', text: asText(content) }]
  const out: Block[] = []
  for (const raw of content) {
    if (!raw || typeof raw !== 'object') {
      out.push({ kind: 'text', text: asText(raw) })
      continue
    }
    const b = raw as Record<string, unknown>
    switch (b.type) {
      case 'text':
        out.push({ kind: 'text', text: asText(b.text) })
        break
      case 'thinking':
      case 'redacted_thinking':
        out.push({ kind: 'thinking', text: asText(b.thinking ?? b.text ?? '[已加密思考]') })
        break
      case 'tool_use':
        out.push({ kind: 'tool_use', name: asText(b.name), input: b.input, id: b.id as string })
        break
      case 'tool_result':
        out.push({
          kind: 'tool_result',
          id: b.tool_use_id as string,
          text: flattenToolResultContent(b.content),
          isError: b.is_error === true,
        })
        break
      case 'image':
      case 'document':
        out.push(mediaBlockFromAnthropic(b))
        break
      default:
        out.push({ kind: 'text', text: asText(b.text ?? raw) })
    }
  }
  return out
}

/** 解析 Anthropic 请求体。非该格式返回 null。 */
function parseAnthropic(obj: Record<string, unknown>): Conversation | null {
  if (!Array.isArray(obj.messages)) return null
  const turns: Turn[] = []
  if (obj.system != null) {
    const sys = Array.isArray(obj.system)
      ? obj.system
          .map((s) => (s && typeof s === 'object' && 'text' in s ? asText((s as { text: unknown }).text) : asText(s)))
          .join('\n')
      : asText(obj.system)
    if (sys.trim()) turns.push({ role: 'system', blocks: [{ kind: 'text', text: sys }] })
  }
  for (const m of obj.messages) {
    if (!m || typeof m !== 'object') {
      turns.push({ role: 'user', blocks: [{ kind: 'text', text: asText(m) }] })
      continue
    }
    const msg = m as Record<string, unknown>
    turns.push({ role: asText(msg.role) || 'user', blocks: anthropicBlocks(msg.content) })
  }
  const meta: Conversation['meta'] = []
  if (typeof obj.model === 'string') meta.push({ label: 'model', value: obj.model })
  if (Array.isArray(obj.tools)) {
    const names = obj.tools
      .map((t) => (t && typeof t === 'object' ? asText((t as { name?: unknown }).name) : ''))
      .filter(Boolean)
    if (names.length) meta.push({ label: 'tools', value: names.join(', ') })
  }
  return { meta, turns }
}

/** 解析单条 Anthropic Messages **响应**(我方折叠的模型回复:`{type:"message",role,content,…}`)。
 *  非该结构返回 null。与请求体不同——响应是单条 assistant message,没有 `messages` 数组。 */
function parseAnthropicResponse(obj: Record<string, unknown>): Conversation | null {
  if (obj.type !== 'message' || !Array.isArray(obj.content)) return null
  const turns: Turn[] = [
    { role: asText(obj.role) || 'assistant', blocks: anthropicBlocks(obj.content) },
  ]
  const meta: Conversation['meta'] = []
  if (typeof obj.model === 'string') meta.push({ label: 'model', value: obj.model })
  if (typeof obj.stop_reason === 'string') meta.push({ label: 'stop_reason', value: obj.stop_reason })
  const usage = obj.usage as Record<string, unknown> | undefined
  if (usage && typeof usage === 'object') {
    const out = usage.output_tokens
    if (typeof out === 'number') meta.push({ label: 'output_tokens', value: String(out) })
  }
  return { meta, turns }
}

/** Kiro userInputMessage / assistantResponseMessage → 归一化 Turn。 */
function kiroMessageToTurn(node: unknown): Turn | null {
  if (!node || typeof node !== 'object') return null
  const n = node as Record<string, unknown>
  const user = n.userInputMessage as Record<string, unknown> | undefined
  if (user && typeof user === 'object') {
    const blocks: Block[] = []
    if (asText(user.content).trim()) blocks.push({ kind: 'text', text: asText(user.content) })
    const ctx = user.userInputMessageContext as Record<string, unknown> | undefined
    const toolResults = ctx && Array.isArray(ctx.toolResults) ? ctx.toolResults : []
    for (const tr of toolResults) {
      if (!tr || typeof tr !== 'object') continue
      const t = tr as Record<string, unknown>
      blocks.push({
        kind: 'tool_result',
        id: asText(t.toolUseId),
        text: flattenToolResultContent(t.content),
        isError: asText(t.status) === 'error',
      })
    }
    if (Array.isArray(user.images)) {
      for (const img of user.images) {
        if (!img || typeof img !== 'object') continue
        const im = img as Record<string, unknown>
        const source = (im.source ?? {}) as Record<string, unknown>
        const hash = blobHashOf(source.bytes) ?? undefined
        const fmt = asText(im.format)
        blocks.push({ kind: 'media', hash, mediaType: fmt ? `image/${fmt}` : '', label: '图片' })
      }
    }
    return { role: 'user', blocks }
  }
  const asst = n.assistantResponseMessage as Record<string, unknown> | undefined
  if (asst && typeof asst === 'object') {
    const blocks: Block[] = []
    if (asText(asst.content).trim()) blocks.push({ kind: 'text', text: asText(asst.content) })
    const toolUses = Array.isArray(asst.toolUses) ? asst.toolUses : []
    for (const tu of toolUses) {
      if (!tu || typeof tu !== 'object') continue
      const t = tu as Record<string, unknown>
      blocks.push({ kind: 'tool_use', name: asText(t.name), input: t.input, id: asText(t.toolUseId) })
    }
    return { role: 'assistant', blocks }
  }
  return null
}

/** 解析 Kiro 线缆报文(conversationState)。非该格式返回 null。 */
function parseKiro(obj: Record<string, unknown>): Conversation | null {
  const cs = obj.conversationState as Record<string, unknown> | undefined
  if (!cs || typeof cs !== 'object') return null
  const turns: Turn[] = []
  if (Array.isArray(cs.history)) {
    for (const h of cs.history) {
      const t = kiroMessageToTurn(h)
      if (t) turns.push(t)
    }
  }
  const cur = kiroMessageToTurn(cs.currentMessage)
  if (cur) turns.push(cur)
  const meta: Conversation['meta'] = []
  if (typeof cs.conversationId === 'string') meta.push({ label: 'conversationId', value: cs.conversationId })
  if (typeof cs.chatTriggerType === 'string') meta.push({ label: 'trigger', value: cs.chatTriggerType })
  return { meta, turns }
}

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === 'object' && v !== null && !Array.isArray(v)
}

/** 尝试将 JSON 字符串解析成对象/数组供 tool_use 美化展示;非法或纯标量保留原串。 */
function tryParseJsonString(v: unknown): unknown {
  if (typeof v !== 'string') return v
  const trimmed = v.trim()
  if (!trimmed || (trimmed[0] !== '{' && trimmed[0] !== '[')) return v
  try {
    const parsed: unknown = JSON.parse(trimmed)
    return parsed && typeof parsed === 'object' ? parsed : v
  } catch {
    return v
  }
}

function formatReasoningMeta(v: unknown): string | null {
  if (!isRecord(v)) return null
  const ordered = ['effort', 'summary', 'context']
  const parts: string[] = []
  const seen = new Set<string>()
  for (const key of [...ordered, ...Object.keys(v)]) {
    if (seen.has(key)) continue
    seen.add(key)
    const val = v[key]
    if (val === undefined || val === null || val === '') continue
    parts.push(`${key}=${typeof val === 'object' ? JSON.stringify(val) : String(val)}`)
  }
  return parts.length > 0 ? parts.join(', ') : null
}

function isSanitizedSummary(v: unknown): v is { count: number; types: unknown[] } {
  return isRecord(v) && typeof v.count === 'number' && Array.isArray(v.types)
}

function summarizeTypes(types: unknown[]): string {
  const counts = new Map<string, number>()
  for (const raw of types) {
    const label = typeof raw === 'string' && raw ? raw : 'unknown'
    counts.set(label, (counts.get(label) ?? 0) + 1)
  }
  return [...counts.entries()].map(([k, n]) => `${k}×${n}`).join(', ')
}

function extractReasoningParts(v: unknown): string[] {
  if (typeof v === 'string') return v.trim() ? [v] : []
  if (!Array.isArray(v)) return []
  const out: string[] = []
  for (const item of v) {
    if (typeof item === 'string') {
      if (item.trim()) out.push(item)
    } else if (isRecord(item) && typeof item.text === 'string' && item.text.trim()) {
      out.push(item.text)
    }
  }
  return out
}

function responsesReasoningBlocks(item: Record<string, unknown>): Block[] {
  const parts = extractReasoningParts(item.summary)
  for (const c of extractReasoningParts(item.content)) {
    if (!parts.includes(c)) parts.push(c)
  }
  if (parts.length > 0) return [{ kind: 'thinking', text: parts.join('\n\n') }]
  if (typeof item.encrypted_content === 'string' && item.encrypted_content.length > 0) {
    return [{ kind: 'thinking', text: '[已加密思考]' }]
  }
  return [{ kind: 'thinking', text: '[无思考摘要]' }]
}

/** OpenAI Responses message.content 块 → 归一化 blocks。 */
function responsesContentBlocks(content: unknown): Block[] {
  if (typeof content === 'string') return [{ kind: 'text', text: content }]
  if (!Array.isArray(content)) return content == null ? [] : [{ kind: 'text', text: asText(content) }]
  const out: Block[] = []
  for (const raw of content) {
    if (!isRecord(raw)) {
      out.push({ kind: 'text', text: asText(raw) })
      continue
    }
    switch (raw.type) {
      case 'input_text':
      case 'output_text':
      case 'text':
        out.push({ kind: 'text', text: asText(raw.text) })
        break
      case 'refusal':
        out.push({ kind: 'text', text: `[refusal] ${asText(raw.refusal ?? raw.text)}` })
        break
      case 'summary_text':
      case 'reasoning_text':
        out.push({ kind: 'thinking', text: asText(raw.text) })
        break
      case 'input_image': {
        const imgUrl = typeof raw.image_url === 'string'
          ? raw.image_url
          : isRecord(raw.image_url) && typeof raw.image_url.url === 'string'
            ? raw.image_url.url
            : undefined
        const hash = blobHashOf(imgUrl) ?? undefined
        out.push({ kind: 'media', hash, mediaType: '', label: '图片' })
        break
      }
      case 'input_file': {
        const hash = blobHashOf(raw.file_data) ?? undefined
        const label = typeof raw.filename === 'string' && raw.filename ? raw.filename : '文档'
        out.push({ kind: 'media', hash, mediaType: '', label })
        break
      }
      default:
        out.push({ kind: 'text', text: asText(raw.text ?? raw) })
    }
  }
  return out
}

function flattenResponsesToolOutput(output: unknown): string {
  if (typeof output === 'string') return output
  if (Array.isArray(output)) {
    return output
      .map((item) => {
        if (typeof item === 'string') return item
        if (isRecord(item)) {
          if (item.type === 'input_image' || item.type === 'image') return '[图片]'
          if ('text' in item) return asText(item.text)
        }
        return asText(item)
      })
      .join('\n')
  }
  return asText(output)
}

function appendTurnBlocks(turns: Turn[], role: string, blocks: Block[], mergeSameRole: boolean): void {
  const prev = turns[turns.length - 1]
  if (mergeSameRole && prev && prev.role === role) {
    prev.blocks.push(...blocks)
  } else {
    turns.push({ role, blocks })
  }
}

/** OpenAI Responses 的 input[] / output[] 扁平项列表 → 归一化 Turn[]。 */
function responsesItemsToTurns(items: unknown[]): Turn[] {
  const turns: Turn[] = []
  for (const raw of items) {
    if (!isRecord(raw)) {
      turns.push({ role: 'user', blocks: [{ kind: 'text', text: asText(raw) }] })
      continue
    }
    const type = typeof raw.type === 'string' ? raw.type : ''
    if (type === 'message' || (!type && typeof raw.role === 'string')) {
      const role = asText(raw.role) || 'user'
      const blocks = responsesContentBlocks(raw.content)
      appendTurnBlocks(turns, role, blocks, role === 'assistant')
      continue
    }
    switch (type) {
      case 'reasoning':
        appendTurnBlocks(turns, 'assistant', responsesReasoningBlocks(raw), true)
        break
      case 'function_call': {
        const id = typeof raw.call_id === 'string' ? raw.call_id : typeof raw.id === 'string' ? raw.id : undefined
        appendTurnBlocks(
          turns,
          'assistant',
          [{ kind: 'tool_use', name: asText(raw.name) || 'function', input: tryParseJsonString(raw.arguments ?? {}), id }],
          true,
        )
        break
      }
      case 'custom_tool_call': {
        const id = typeof raw.call_id === 'string' ? raw.call_id : typeof raw.id === 'string' ? raw.id : undefined
        appendTurnBlocks(
          turns,
          'assistant',
          [{ kind: 'tool_use', name: asText(raw.name) || 'custom_tool', input: tryParseJsonString(raw.input ?? ''), id }],
          true,
        )
        break
      }
      case 'local_shell_call': {
        const id = typeof raw.call_id === 'string' ? raw.call_id : typeof raw.id === 'string' ? raw.id : undefined
        appendTurnBlocks(
          turns,
          'assistant',
          [{ kind: 'tool_use', name: 'local_shell', input: raw.action ?? raw, id }],
          true,
        )
        break
      }
      case 'web_search_call': {
        const id = typeof raw.id === 'string' ? raw.id : undefined
        appendTurnBlocks(
          turns,
          'assistant',
          [{ kind: 'tool_use', name: 'web_search', input: raw.action ?? { status: raw.status ?? 'completed' }, id }],
          true,
        )
        break
      }
      case 'mcp_call': {
        const id = typeof raw.id === 'string' ? raw.id : undefined
        const name = typeof raw.server_label === 'string' && raw.server_label
          ? `${raw.server_label}/${asText(raw.name)}`
          : asText(raw.name) || 'mcp'
        const blocks: Block[] = [{ kind: 'tool_use', name, input: tryParseJsonString(raw.arguments ?? {}), id }]
        if (raw.error !== undefined && raw.error !== null) {
          blocks.push({ kind: 'tool_result', id, text: asText(raw.error), isError: true })
        } else if (raw.output !== undefined && raw.output !== null) {
          blocks.push({ kind: 'tool_result', id, text: flattenResponsesToolOutput(raw.output) })
        }
        appendTurnBlocks(turns, 'assistant', blocks, true)
        break
      }
      case 'function_call_output':
      case 'custom_tool_call_output':
      case 'local_shell_call_output': {
        const id = typeof raw.call_id === 'string' ? raw.call_id : typeof raw.id === 'string' ? raw.id : undefined
        appendTurnBlocks(
          turns,
          'tool',
          [{
            kind: 'tool_result',
            id,
            text: flattenResponsesToolOutput(raw.output),
            isError: raw.status === 'failed' || raw.is_error === true,
          }],
          true,
        )
        break
      }
      case 'item_reference':
        appendTurnBlocks(turns, 'system', [{ kind: 'text', text: `[item_reference: ${asText(raw.id)}]` }], true)
        break
      case 'compaction':
      case 'compaction_summary':
        appendTurnBlocks(turns, 'system', [{ kind: 'text', text: '[已压缩历史上下文]' }], false)
        break
      default: {
        const role = typeof raw.role === 'string' && raw.role ? raw.role : type || 'item'
        turns.push({ role, blocks: [{ kind: 'text', text: asText(raw) }] })
      }
    }
  }
  return turns
}

/** 解析 OpenAI Responses 响应(流式 response.completed/incomplete/failed 包装帧,或非流式 object="response")。 */
function parseResponsesResponse(obj: Record<string, unknown>): Conversation | null {
  const isEventWrapper =
    typeof obj.type === 'string' &&
    obj.type.startsWith('response.') &&
    isRecord(obj.response) &&
    (Array.isArray(obj.response.output) ||
      obj.response.object === 'response' ||
      typeof obj.response.status === 'string')
  const isDirectResponse =
    (obj.object === 'response' || typeof obj.status === 'string') && Array.isArray(obj.output)

  if (!isEventWrapper && !isDirectResponse) return null

  const resp = (isEventWrapper ? obj.response : obj) as Record<string, unknown>
  const turns = Array.isArray(resp.output) ? responsesItemsToTurns(resp.output) : []
  if (turns.length === 0 && typeof resp.output_text === 'string' && resp.output_text.trim()) {
    turns.push({ role: 'assistant', blocks: [{ kind: 'text', text: resp.output_text }] })
  }
  if (isRecord(resp.error) && (resp.error.message || resp.error.code)) {
    const code = typeof resp.error.code === 'string' && resp.error.code ? `${resp.error.code}: ` : ''
    turns.push({
      role: 'error',
      blocks: [{ kind: 'text', text: `${code}${asText(resp.error.message ?? resp.error)}` }],
    })
  }

  const meta: Conversation['meta'] = []
  if (typeof resp.model === 'string') meta.push({ label: 'model', value: resp.model })
  const status = typeof resp.status === 'string' ? resp.status : isEventWrapper ? asText(obj.type) : ''
  if (status) meta.push({ label: 'status', value: status })
  const reasoning = formatReasoningMeta(resp.reasoning)
  if (reasoning) meta.push({ label: 'reasoning', value: reasoning })
  if (isRecord(resp.incomplete_details) && typeof resp.incomplete_details.reason === 'string') {
    meta.push({ label: 'incomplete', value: resp.incomplete_details.reason })
  }
  if (typeof resp.service_tier === 'string') meta.push({ label: 'service_tier', value: resp.service_tier })
  if (typeof obj.safety_buffering === 'boolean') {
    meta.push({ label: 'safety_buffering', value: String(obj.safety_buffering) })
  }
  if (isRecord(resp.usage)) {
    const outTokens = resp.usage.output_tokens
    if (typeof outTokens === 'number') {
      const details = isRecord(resp.usage.output_tokens_details) ? resp.usage.output_tokens_details : null
      const rTokens = details && typeof details.reasoning_tokens === 'number' ? details.reasoning_tokens : null
      meta.push({
        label: 'output_tokens',
        value: rTokens !== null && rTokens > 0 ? `${outTokens} (reasoning ${rTokens})` : String(outTokens),
      })
    }
  }
  return { meta, turns }
}

/** 解析 OpenAI Responses 请求体(客户端 /v1/responses 请求,或 Codex 脱敏上游 response.create 帧)。 */
function parseResponsesRequest(obj: Record<string, unknown>): Conversation | null {
  if (obj.type === 'error') return null
  const isResponseCreate = obj.type === 'response.create'
  const hasArrayInput = Array.isArray(obj.input)
  const hasStringInput =
    typeof obj.input === 'string' &&
    (typeof obj.model === 'string' ||
      typeof obj.instructions === 'string' ||
      obj.reasoning != null ||
      obj.max_output_tokens != null ||
      obj.tools != null ||
      obj.store != null ||
      obj.stream != null)
  const hasSanitizedInput =
    isSanitizedSummary(obj.input) &&
    (isResponseCreate ||
      typeof obj.model === 'string' ||
      obj.reasoning != null ||
      typeof obj.previous_response_id === 'string')

  if (!isResponseCreate && !hasArrayInput && !hasStringInput && !hasSanitizedInput) return null

  const turns: Turn[] = []
  if (typeof obj.instructions === 'string' && obj.instructions.trim()) {
    turns.push({ role: 'system', blocks: [{ kind: 'text', text: obj.instructions }] })
  }
  if (typeof obj.input === 'string') {
    if (obj.input.length > 0) {
      turns.push({ role: 'user', blocks: [{ kind: 'text', text: obj.input }] })
    }
  } else if (Array.isArray(obj.input)) {
    turns.push(...responsesItemsToTurns(obj.input))
  } else if (isSanitizedSummary(obj.input)) {
    const summary = obj.input.count === 0
      ? '脱敏上游请求摘要：input 为空（0 项，可能为预热帧或仅增量续传）；正文已按安全策略脱敏。'
      : `脱敏上游请求摘要：input 共 ${obj.input.count} 项（${summarizeTypes(obj.input.types)}）；用户正文与工作区元数据已按安全策略脱敏，完整内容见「用户原始报文」。`
    turns.push({ role: 'upstream', blocks: [{ kind: 'text', text: summary }] })
  }

  const meta: Conversation['meta'] = []
  if (isResponseCreate) meta.push({ label: 'type', value: 'response.create' })
  if (typeof obj.model === 'string') meta.push({ label: 'model', value: obj.model })
  const reasoning = formatReasoningMeta(obj.reasoning)
  if (reasoning) meta.push({ label: 'reasoning', value: reasoning })
  if (typeof obj.previous_response_id === 'string') {
    meta.push({ label: 'previous_response_id', value: obj.previous_response_id })
  }
  if (typeof obj.max_output_tokens === 'number') {
    meta.push({ label: 'max_output_tokens', value: String(obj.max_output_tokens) })
  }
  if (typeof obj.service_tier === 'string') meta.push({ label: 'service_tier', value: obj.service_tier })
  if (typeof obj.generate === 'boolean') meta.push({ label: 'generate', value: String(obj.generate) })
  if (typeof obj.parallel_tool_calls === 'boolean') {
    meta.push({ label: 'parallel_tool_calls', value: String(obj.parallel_tool_calls) })
  }
  if (Array.isArray(obj.include) && obj.include.length > 0) {
    meta.push({ label: 'include', value: obj.include.map((x) => asText(x)).join(', ') })
  }
  if (Array.isArray(obj.tools) && obj.tools.length > 0) {
    const names = obj.tools
      .map((t) => (isRecord(t) ? asText(t.name ?? t.type) : ''))
      .filter(Boolean)
    if (names.length > 0) meta.push({ label: 'tools', value: names.join(', ') })
  } else if (isSanitizedSummary(obj.tools)) {
    meta.push({
      label: 'tools',
      value: obj.tools.count > 0 ? `${obj.tools.count} (${summarizeTypes(obj.tools.types)})` : '0',
    })
  }
  if (isRecord(obj.client_metadata) && Array.isArray(obj.client_metadata.keys) && obj.client_metadata.keys.length > 0) {
    meta.push({
      label: 'client_metadata',
      value: obj.client_metadata.keys.map((k) => asText(k)).join(', '),
    })
  }

  return { meta, turns }
}

function parseConversation(raw: string): Conversation | null {
  try {
    const obj: unknown = JSON.parse(raw)
    if (!isRecord(obj)) return null
    return (
      parseAnthropic(obj) ??
      parseAnthropicResponse(obj) ??
      parseKiro(obj) ??
      parseResponsesResponse(obj) ??
      parseResponsesRequest(obj)
    )
  } catch {
    return null
  }
}

// ── 媒体渲染 ─────────────────────────────────────────────────────────────────
/** base64 magic 字节兜底推断 MIME(Kiro 线缆 blob 无 media_type 时)。 */
function sniffMediaType(data: string): string {
  if (data.startsWith('iVBOR')) return 'image/png'
  if (data.startsWith('/9j/')) return 'image/jpeg'
  if (data.startsWith('R0lGOD')) return 'image/gif'
  if (data.startsWith('UklGR')) return 'image/webp'
  if (data.startsWith('JVBER')) return 'application/pdf'
  return ''
}

// 安全 MIME 白名单:media_type 是**客户可控**的不可信值。只对已知安全类型生成 data URI——
// 内联渲染的图片(<img> 不执行脚本)与可下载文档(PDF)。其余(如 text/html、svg)**不生成
// data URI**,仅占位,杜绝「data:text/html 下载链接被中键/Ctrl 点开新标签执行任意 JS」(审查 high)。
const SAFE_IMAGE_TYPES = new Set([
  'image/png',
  'image/jpeg',
  'image/gif',
  'image/webp',
  'image/avif',
  'image/bmp',
])
const SAFE_DOWNLOAD_TYPES = new Set(['application/pdf'])

/** 单个媒体超过此 base64 字节数不自动拉取,点击再加载(防多图/大 PDF 打开详情即并发拉取数十 MB)。 */
export const AUTO_LOAD_BLOB_BYTES = 512 * 1024

function MediaView({ block, blobs }: { block: Extract<Block, { kind: 'media' }>; blobs: BlobSource }) {
  const blob = block.hash ? blobs.map.get(block.hash) : undefined
  const inlineData = blob?.data
  const [requested, setRequested] = useState(() => !blob || blob.bytes <= AUTO_LOAD_BLOB_BYTES)
  // 只有注册在本条日志里的 hash 且已知 logId 才去取正文(后端也会校验归属);大媒体点击后再拉,仍订阅已有缓存。
  // 兼容旧后端:若详情已内联返回 blob.data,直接复用而不向旧后端请求不存在的 /blobs/{hash}。
  const { data: fetchedData, isError } = useLogBlob(
    blobs.logId,
    blob?.hash,
    requested && inlineData === undefined,
  )
  const data = inlineData ?? fetchedData
  if (!blob || (blobs.logId === undefined && inlineData === undefined)) {
    // 旧日志/URL 图/拦截审核等无 blob:仅占位。
    return <p className="text-xs italic text-muted-foreground">[{block.label}]</p>
  }
  // blob.bytes 是 base64 文本长度;原始体积 ≈ ×3/4。展示估算原始大小。
  const origKb = `${((blob.bytes * 3) / 4 / 1024).toFixed(1)} KB`
  if (!requested && (inlineData !== undefined || data === undefined)) {
    return (
      <button
        type="button"
        onClick={() => setRequested(true)}
        className="inline-flex items-center gap-1.5 rounded-xl border border-border px-2.5 py-1 text-xs text-muted-foreground hover:bg-black/5 dark:hover:bg-white/5"
      >
        [{block.label} · ~{origKb} · 点击加载]
      </button>
    )
  }
  if (data === undefined) {
    return (
      <p className="text-xs italic text-muted-foreground">
        [{block.label} · ~{origKb}{isError ? '(加载失败)' : '(加载中…)'}]
      </p>
    )
  }
  const mediaType = block.mediaType || blob.media_type || sniffMediaType(data) || 'application/octet-stream'

  if (SAFE_IMAGE_TYPES.has(mediaType)) {
    return (
      <div className="space-y-1">
        <img
          src={`data:${mediaType};base64,${data}`}
          alt={block.label}
          className="max-h-80 max-w-full rounded-xl border border-border object-contain"
        />
        <p className="text-xs text-muted-foreground">
          {mediaType} · ~{origKb}
        </p>
      </div>
    )
  }
  if (SAFE_DOWNLOAD_TYPES.has(mediaType)) {
    return (
      <a
        href={`data:${mediaType};base64,${data}`}
        download={`${block.label}.pdf`}
        className="inline-flex items-center gap-1.5 rounded-xl border border-border px-3 py-1.5 text-xs hover:bg-black/5 dark:hover:bg-white/5"
      >
        📄 {block.label} · {mediaType} · ~{origKb}(点击下载)
      </a>
    )
  }
  // 未知/不安全 MIME:不生成 data URI(原始视图仍可看 base64),仅占位标注类型。
  return (
    <p className="text-xs italic text-muted-foreground">
      [{block.label} · {mediaType} · ~{origKb}(未知类型,见原始视图)]
    </p>
  )
}

// ── 渲染 ─────────────────────────────────────────────────────────────────────
const ROLE_STYLE: Record<string, string> = {
  system: 'bg-amber-100 text-amber-700 dark:bg-amber-400/10 dark:text-amber-300',
  developer: 'bg-amber-100 text-amber-700 dark:bg-amber-400/10 dark:text-amber-300',
  user: 'bg-sky-100 text-sky-700 dark:bg-sky-400/10 dark:text-sky-300',
  assistant: 'bg-emerald-100 text-emerald-700 dark:bg-emerald-400/10 dark:text-emerald-300',
  tool: 'bg-violet-100 text-violet-700 dark:bg-violet-400/10 dark:text-violet-300',
  upstream: 'bg-slate-100 text-slate-700 dark:bg-slate-400/10 dark:text-slate-300',
  error: 'bg-rose-100 text-rose-700 dark:bg-rose-400/10 dark:text-rose-300',
}

function BlockView({ block, blobs }: { block: Block; blobs: BlobSource }) {
  switch (block.kind) {
    case 'text':
      return <Markdown>{block.text}</Markdown>
    case 'thinking':
      return (
        <div className="rounded-xl border border-dashed border-border bg-black/[0.03] px-3 py-2 dark:bg-white/[0.03]">
          <p className="mb-1 text-xs font-semibold uppercase tracking-wider text-muted-foreground">thinking</p>
          <Markdown>{block.text}</Markdown>
        </div>
      )
    case 'tool_use':
      return (
        <div className="rounded-xl border border-border px-3 py-2">
          <p className="mb-1 text-xs font-semibold uppercase tracking-wider text-muted-foreground">
            tool_use · <span className="font-mono normal-case text-foreground">{block.name}</span>
          </p>
          <pre className="overflow-auto rounded-lg bg-ink/90 p-2 text-xs text-white/90">
            {typeof block.input === 'string' ? block.input : JSON.stringify(block.input, null, 2)}
          </pre>
        </div>
      )
    case 'tool_result':
      return (
        <div className={cn('rounded-xl border px-3 py-2', block.isError ? 'border-rose-300' : 'border-border')}>
          <p className="mb-1 text-xs font-semibold uppercase tracking-wider text-muted-foreground">
            tool_result{block.isError ? ' · error' : ''}
          </p>
          <pre className="max-h-72 overflow-auto rounded-lg bg-black/5 p-2 text-xs whitespace-pre-wrap break-words dark:bg-white/5">
            {block.text}
          </pre>
        </div>
      )
    case 'media':
      return <MediaView block={block} blobs={blobs} />
  }
}

function ConversationView({ conv, blobs }: { conv: Conversation; blobs: BlobSource }) {
  return (
    <div className="space-y-3">
      {conv.meta.length > 0 && (
        <div className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-muted-foreground">
          {conv.meta.map((m) => (
            <span key={m.label} className="break-all">
              <span className="font-semibold">{m.label}:</span> <span className="font-mono">{m.value}</span>
            </span>
          ))}
        </div>
      )}
      {conv.turns.length === 0 ? (
        <p className="text-xs italic text-muted-foreground">(无对话内容)</p>
      ) : (
        conv.turns.map((turn, i) => (
          <div key={i} className="rounded-2xl border border-border/60 p-3">
            <Badge className={cn('mb-2', ROLE_STYLE[turn.role] ?? 'bg-black/5 dark:bg-white/5')}>{turn.role}</Badge>
            <div className="space-y-2">
              {turn.blocks.length === 0 ? (
                <p className="text-xs italic text-muted-foreground">(空)</p>
              ) : (
                turn.blocks.map((b, j) => <BlockView key={j} block={b} blobs={blobs} />)
              )}
            </div>
          </div>
        ))
      )}
    </div>
  )
}

function prettyJson(raw: string): string {
  try {
    return JSON.stringify(JSON.parse(raw), null, 2)
  } catch {
    return raw
  }
}

interface PayloadViewProps {
  raw: string
  mode: PayloadMode
  /** 报文所属日志 id(媒体正文按 `id + hash` 取;非日志页面可省略)。 */
  logId?: number
  blobs?: LogBlob[]
}

/** 单份报文展示:formatted 解析成对话 + Markdown(图片/文档按需从 blob 取来渲染);raw 美化 JSON。
 *  formatted 解析失败(非 Anthropic/Kiro/OpenAI Responses 结构,或已截断为非法 JSON)自动回退到 raw。 */
export function PayloadView({ raw, mode, logId, blobs }: PayloadViewProps) {
  const conv = useMemo(() => (mode === 'formatted' ? parseConversation(raw) : null), [raw, mode])
  const blobSource = useMemo<BlobSource>(
    () => ({ logId, map: new Map((blobs ?? []).map((b) => [b.hash, b])) }),
    [logId, blobs],
  )

  if (mode === 'formatted' && conv) {
    return (
      <div className="max-h-[28rem] overflow-auto rounded-2xl bg-black/5 p-3 dark:bg-white/5">
        <ConversationView conv={conv} blobs={blobSource} />
      </div>
    )
  }
  return (
    <pre className="max-h-[28rem] overflow-auto rounded-2xl bg-black/5 p-3 text-xs leading-relaxed whitespace-pre-wrap break-all dark:bg-white/5">
      {prettyJson(raw)}
    </pre>
  )
}
