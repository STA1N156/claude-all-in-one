/** 账号 `extra.egress_geo` 里的紧凑地理与属性快照（严格无凭据）。 */
export interface AccountEgressGeo {
  exit_ip?: string | null
  ip_type: string
  stability: string
  risk_score?: number | null
  country_code?: string | null
  region?: string | null
  city?: string | null
  iana_timezone?: string | null
  isp?: string | null
  asn?: number | null
  suggested_locales?: string[]
}

export interface EgressPoolStats {
  total_proxies: number
  by_status?: Record<string, number>
  by_ip_type?: Record<string, number>
  by_country?: Record<string, number>
  by_protocol?: Record<string, number>
  by_stability?: Record<string, number>
  active_leases: number
  active_leases_by_provider?: Record<string, number>
  active_taints: number
  needs_review_count: number
}

export interface EgressPoolHealth {
  status: string
  version: string
  uptime_secs: number
}

export type EgressPoolStatus =
  | {
      configured: false
      online: false
    }
  | {
      configured: true
      online: true
      default_exclusivity: string
      health?: EgressPoolHealth | null
      stats?: EgressPoolStats | null
    }
  | {
      configured: true
      online: false
      default_exclusivity: string
      error?: string | null
    }

export interface EgressPoolBoundAccount {
  account_id: string
  provider: string
  lane: 'primary' | string
  disabled: boolean
}

export interface EgressPoolTaint {
  id: string
  proxy_id: string
  provider?: string | null
  severity: 'soft' | 'hard' | string
  reason: string
  source?: string | null
  created_at: string
  expires_at?: string | null
}

export interface EgressPoolGeoFacts {
  country_code?: string | null
  region?: string | null
  city?: string | null
  iana_timezone?: string | null
  asn?: number | null
  asn_org?: string | null
  isp?: string | null
  is_native_ip?: boolean | null
  suggested_locales?: string[]
}

export interface EgressPoolProxyItem {
  id: string
  label?: string | null
  tags: string[]
  notes?: string | null
  host: string
  port: number
  has_auth: boolean
  redacted_url: string
  supported_protocols: string[]
  preferred_protocol?: string | null
  status: string
  exit_ip?: string | null
  ip_type: string
  stability: string
  anonymity: string
  risk_score?: number | null
  confidence: string
  needs_review: boolean
  geo: EgressPoolGeoFacts
  latency_ms?: number | null
  max_leases: number
  active_leases_count: number
  active_lease_providers: Record<string, number>
  active_taints: EgressPoolTaint[]
  bound_accounts: EgressPoolBoundAccount[]
  last_probed_at?: string | null
}

export interface EgressPoolProxiesResponse {
  items: EgressPoolProxyItem[]
  total: number
}

export interface EgressPoolSyncDetail {
  account_id: string
  provider: string
  lane: string
  outcome: 'synced' | 'adopted' | 'already_synced' | 'unmatched' | 'ambiguous' | 'failed' | string
  proxy_id?: string | null
  lease_id?: string | null
  reason?: string | null
}

export interface EgressPoolSyncResult {
  synced: number
  adopted: number
  already_synced: number
  unmatched: number
  ambiguous: number
  failed: number
  details: EgressPoolSyncDetail[]
}

export interface CreateEgressTaintPayload {
  provider?: string | null
  severity: 'soft' | 'hard'
  reason: string
  ttl_secs?: number | null
}
