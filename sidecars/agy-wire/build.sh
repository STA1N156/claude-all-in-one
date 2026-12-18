#!/bin/sh
# 构建 agy-wire。必须用官方 agy 同一上游 Go 提交编译,TLS ClientHello 才与 agy 逐字段一致。
# 2026-12-10 官方 1.5.28 改用 747bcf6f41(1.5.9~1.5.27 是 298f53e483)。两者之间 crypto/tls 改了握手:
# 默认发 TLS 1.3 ECH GREASE、不再发 signature_algorithms_cert、P-384 成为第 2 个默认 key share ——
# 不跟着换,UA 写 1.5.28 而握手还是旧版,一眼就对不上。
# 工具链:git -C ~/sdk/gosrc fetch && git -C ~/sdk/gosrc worktree add ~/sdk/gosrc-747 747bcf6f41 &&
#        cd ~/sdk/gosrc-747/src && GOROOT_BOOTSTRAP=~/sdk/gosrc ./make.bash
set -eu
GO="${AGY_WIRE_GO:-$HOME/sdk/gosrc-747/bin/go}"
"$GO" version | grep -q 'devel_747bcf6f41' || { echo "需要 Go@747bcf6f41 工具链(当前: $("$GO" version))" >&2; exit 1; }
cd "$(dirname "$0")"
GOTOOLCHAIN=local "$GO" test ./...
GOTOOLCHAIN=local CGO_ENABLED=0 "$GO" build -trimpath -o "${1:-agy-wire}" ./cmd/agy-wire
echo "built ${1:-agy-wire}"
