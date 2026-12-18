// @vitest-environment happy-dom
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'

import { queryKeys } from '@/lib/query-keys'

import { PayloadView } from './PayloadView'
import type { LogBlob } from './types'

function render(node: ReactNode, seed?: (qc: QueryClient) => void): string {
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  seed?.(qc)
  return renderToStaticMarkup(<QueryClientProvider client={qc}>{node}</QueryClientProvider>)
}

describe('PayloadView OpenAI Responses 格式化', () => {
  it('解析字符串 input 的 /v1/responses 客户端请求，并在 raw 模式切回原始 JSON', () => {
    const raw = JSON.stringify({
      model: 'gpt-6.3-astra',
      max_output_tokens: 256,
      input: '请用一句话总结变更',
      reasoning: { effort: 'high', summary: 'auto' },
    })

    const formatted = render(<PayloadView raw={raw} mode="formatted" />)
    expect(formatted).toContain('gpt-6.3-astra')
    expect(formatted).toContain('effort=high, summary=auto')
    expect(formatted).toContain('256')
    expect(formatted).toContain('user')
    expect(formatted).toContain('请用一句话总结变更')
    expect(formatted).not.toContain('&quot;max_output_tokens&quot;')

    const rawHtml = render(<PayloadView raw={raw} mode="raw" />)
    expect(rawHtml).toContain('&quot;max_output_tokens&quot;: 256')
  })

  it('解析多轮 Responses 请求数组：instructions、developer、媒体 blob/外链占位、思考摘要、函数与自定义工具调用及结果', () => {
    const png = 'iVBORw0KGgo' + 'B'.repeat(200)
    const blob: LogBlob = { hash: 'img1', media_type: 'image/png', bytes: png.length }
    const raw = JSON.stringify({
      model: 'gpt-6.3-astra',
      instructions: 'You are a careful engineer.',
      tools: [{ type: 'function', name: 'exec_command' }, { type: 'web_search' }],
      input: [
        {
          type: 'message',
          role: 'developer',
          content: [{ type: 'input_text', text: 'Follow repo rules.' }],
        },
        {
          type: 'message',
          role: 'user',
          content: [
            { type: 'input_text', text: 'Inspect screenshot' },
            { type: 'input_image', image_url: 'blob:img1' },
            { type: 'input_image', image_url: 'https://evil.example/tracker.png' },
            { type: 'input_file', filename: 'spec.pdf' },
          ],
        },
        {
          type: 'reasoning',
          summary: [{ type: 'summary_text', text: 'Check git status first.' }],
          encrypted_content: 'gAAAAAB...',
        },
        {
          type: 'function_call',
          call_id: 'call_1',
          name: 'exec_command',
          arguments: '{"cmd":"git status"}',
        },
        {
          type: 'custom_tool_call',
          call_id: 'call_2',
          name: 'apply_patch',
          input: '*** Begin Patch\n*** End Patch',
        },
        {
          type: 'function_call_output',
          call_id: 'call_1',
          output: 'On branch main',
        },
        {
          type: 'custom_tool_call_output',
          call_id: 'call_2',
          output: [{ type: 'input_text', text: 'patched ok' }],
        },
      ],
    })

    const html = render(<PayloadView raw={raw} mode="formatted" logId={42} blobs={[blob]} />, (qc) => {
      qc.setQueryData(queryKeys.logs.blob(42, 'img1'), png)
    })

    expect(html).toContain('You are a careful engineer.')
    expect(html).toContain('developer')
    expect(html).toContain('Follow repo rules.')
    expect(html).toContain('Inspect screenshot')
    expect(html).toContain(`data:image/png;base64,${png}`)
    // 外链图片绝不直接渲染 <img src="https://...">
    expect(html).not.toContain('evil.example')
    expect(html).toContain('[spec.pdf]')
    expect(html).toContain('thinking')
    expect(html).toContain('Check git status first.')
    expect(html).toContain('exec_command')
    expect(html).toContain('&quot;cmd&quot;: &quot;git status&quot;')
    expect(html).toContain('apply_patch')
    expect(html).toContain('On branch main')
    expect(html).toContain('patched ok')
    expect(html).toContain('exec_command, web_search')
  })

  it('解析 Codex 脱敏上游 response.create 帧与空输入预热帧', () => {
    const turnFrame = JSON.stringify({
      type: 'response.create',
      model: 'gpt-6.3-astra',
      stream: true,
      store: false,
      previous_response_id: 'resp_prev_123',
      parallel_tool_calls: true,
      reasoning: { effort: 'high', summary: 'auto', context: 'all_turns' },
      include: ['reasoning.encrypted_content'],
      input: { count: 4, types: ['message', 'reasoning', 'function_call', 'message'] },
      tools: { count: 3, types: ['function', 'function', 'web_search'] },
      client_metadata: { keys: ['x-codex-turn-metadata'] },
    })

    const html = render(<PayloadView raw={turnFrame} mode="formatted" />)
    expect(html).toContain('response.create')
    expect(html).toContain('resp_prev_123')
    expect(html).toContain('effort=high, summary=auto, context=all_turns')
    expect(html).toContain('3 (function×2, web_search×1)')
    expect(html).toContain('x-codex-turn-metadata')
    expect(html).toContain('upstream')
    expect(html).toContain('input 共 4 项（message×2, reasoning×1, function_call×1）')

    const prewarmFrame = JSON.stringify({
      type: 'response.create',
      generate: false,
      model: 'gpt-6.3-astra',
      input: { count: 0, types: [] },
    })
    const prewarmHtml = render(<PayloadView raw={prewarmFrame} mode="formatted" />)
    expect(prewarmHtml).toContain('generate')
    expect(prewarmHtml).toContain('input 为空（0 项')
  })

  it('解析流式 response.completed 包装帧（含思考摘要、纯加密思考、回复正文、工具调用与用量）', () => {
    const raw = JSON.stringify({
      type: 'response.completed',
      sequence_number: 18,
      safety_buffering: false,
      response: {
        id: 'resp_99',
        object: 'response',
        status: 'completed',
        model: 'gpt-6.3-astra',
        reasoning: { effort: 'medium', summary: 'auto' },
        usage: {
          input_tokens: 1200,
          output_tokens: 465,
          output_tokens_details: { reasoning_tokens: 138 },
        },
        output: [
          {
            type: 'reasoning',
            id: 'rs_1',
            summary: [{ type: 'summary_text', text: 'First verify the endpoint mapping.' }],
            encrypted_content: 'enc_1',
          },
          {
            type: 'reasoning',
            id: 'rs_2',
            summary: [],
            encrypted_content: 'enc_2',
          },
          {
            type: 'message',
            role: 'assistant',
            status: 'completed',
            content: [{ type: 'output_text', text: '已修复接口显示与格式化解析。' }],
          },
          {
            type: 'function_call',
            call_id: 'fc_1',
            name: 'read_file',
            arguments: '{"path":"PayloadView.tsx"}',
          },
        ],
      },
    })

    const html = render(<PayloadView raw={raw} mode="formatted" />)
    expect(html).toContain('gpt-6.3-astra')
    expect(html).toContain('completed')
    expect(html).toContain('safety_buffering')
    expect(html).toContain('465 (reasoning 138)')
    expect(html).toContain('First verify the endpoint mapping.')
    expect(html).toContain('[已加密思考]')
    expect(html).toContain('已修复接口显示与格式化解析。')
    expect(html).toContain('read_file')
    expect(html).toContain('&quot;path&quot;: &quot;PayloadView.tsx&quot;')
  })

  it('解析非流式 object=response 与 response.failed 错误响应', () => {
    const direct = JSON.stringify({
      id: 'resp_direct',
      object: 'response',
      status: 'completed',
      model: 'gpt-6.3-astra',
      output: [
        { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'Direct reply' }] },
      ],
    })
    expect(render(<PayloadView raw={direct} mode="formatted" />)).toContain('Direct reply')

    const failed = JSON.stringify({
      type: 'response.failed',
      response: {
        object: 'response',
        status: 'failed',
        model: 'gpt-6.3-astra',
        output: [],
        error: { code: 'server_error', message: 'Upstream failed' },
      },
    })
    const failedHtml = render(<PayloadView raw={failed} mode="formatted" />)
    expect(failedHtml).toContain('failed')
    expect(failedHtml).toContain('server_error: Upstream failed')
  })

  it('脏输入边界：畸形 arguments 字符串、空思考项、截断 JSON 与错误体均安全降级', () => {
    const dirty = JSON.stringify({
      model: 'gpt-6.3-astra',
      input: [
        { type: 'reasoning', summary: [] },
        { type: 'function_call', name: 'broken_tool', arguments: '{"unterminated": ' },
      ],
    })
    const dirtyHtml = render(<PayloadView raw={dirty} mode="formatted" />)
    expect(dirtyHtml).toContain('[无思考摘要]')
    expect(dirtyHtml).toContain('broken_tool')
    expect(dirtyHtml).toContain('{&quot;unterminated&quot;: ')

    // 错误响应体与无关 JSON 不误判为对话,保持 raw pretty JSON
    const errRaw = JSON.stringify({ type: 'error', error: { message: 'bad request' } })
    expect(render(<PayloadView raw={errRaw} mode="formatted" />)).toContain('&quot;type&quot;: &quot;error&quot;')

    const unrelated = JSON.stringify({ foo: 'bar', count: 1 })
    expect(render(<PayloadView raw={unrelated} mode="formatted" />)).toContain('&quot;foo&quot;: &quot;bar&quot;')

    const truncated = '{"model":"gpt-6.3-astra","input":[{"type":"message"'
    expect(render(<PayloadView raw={truncated} mode="formatted" />)).toContain(truncated.replace(/"/g, '&quot;'))
  })

  it('不破坏原有 Anthropic 与 Kiro 报文解析', () => {
    const anthropic = JSON.stringify({
      model: 'claude-opus-4-6',
      messages: [{ role: 'user', content: 'hi anthropic' }],
    })
    expect(render(<PayloadView raw={anthropic} mode="formatted" />)).toContain('hi anthropic')

    const kiro = JSON.stringify({
      conversationState: {
        conversationId: 'conv-1',
        currentMessage: { userInputMessage: { content: 'hi kiro' } },
      },
    })
    const kiroHtml = render(<PayloadView raw={kiro} mode="formatted" />)
    expect(kiroHtml).toContain('conv-1')
    expect(kiroHtml).toContain('hi kiro')
  })
})
