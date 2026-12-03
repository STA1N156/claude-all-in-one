#!/bin/sh
# 构建 agy-wire。必须用 agy 1.5.9 同一上游 Go 提交(298f53e483)编译,TLS ClientHello 才与 agy 逐字段一致
# (go1.27.4 缺 signature_algorithms_cert 里的 ML-DSA;go1.26 连 signature_algorithms 都缺)。
# 工具链:git clone https://go.googlesource.com/go ~/sdk/gosrc && cd ~/sdk/gosrc && git checkout 298f53e483 &&
#        cd src && GOROOT_BOOTSTRAP=<go1.27.x> ./make.bash
set -eu
GO="${AGY_WIRE_GO:-$HOME/sdk/gosrc/bin/go}"
"$GO" version | grep -q 'devel_298f53e483' || { echo "需要 Go@298f53e483 工具链(当前: $("$GO" version))" >&2; exit 1; }
cd "$(dirname "$0")"
GOTOOLCHAIN=local "$GO" test ./...
GOTOOLCHAIN=local CGO_ENABLED=0 "$GO" build -trimpath -o "${1:-agy-wire}" ./cmd/agy-wire
echo "built ${1:-agy-wire}"
