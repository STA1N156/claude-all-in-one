import { Badge } from '@/components/ui/badge'
import { providerForAccount, providerDisplayName } from '@/lib/providers'

export function ProviderBadge({ provider }: { provider: string }) {
  const definition = providerForAccount(provider)
  return (
    <Badge
      variant="muted"
      className="border"
      style={{ color: definition?.color, borderColor: `${definition?.color ?? '#888'}55` }}
    >
      {providerDisplayName(provider)}
    </Badge>
  )
}
