import { api } from '@/lib/api'

import type {
  CreateEgressTaintPayload,
  EgressPoolProxiesResponse,
  EgressPoolStatus,
  EgressPoolSyncResult,
  EgressPoolTaint,
} from './types'

export async function fetchEgressPoolStatus(): Promise<EgressPoolStatus> {
  const response = await api.get<EgressPoolStatus>('/egress-pool/status')
  return response.data
}

export async function fetchEgressPoolProxies(params?: {
  status?: string
  country?: string
  ip_type?: string
  protocol?: string
  available_for_provider?: string
  search?: string
  limit?: number
}): Promise<EgressPoolProxiesResponse> {
  const response = await api.get<EgressPoolProxiesResponse>('/egress-pool/proxies', { params })
  return response.data
}

export async function syncExistingEgressLeases(): Promise<EgressPoolSyncResult> {
  const response = await api.post<EgressPoolSyncResult>(
    '/egress-pool/sync-existing',
    {},
    { timeout: 120_000 },
  )
  return response.data
}

export async function reportEgressProxyTaint(
  proxyId: string,
  payload: CreateEgressTaintPayload,
): Promise<EgressPoolTaint> {
  const response = await api.post<EgressPoolTaint>(
    `/egress-pool/proxies/${encodeURIComponent(proxyId)}/taint`,
    payload,
  )
  return response.data
}
