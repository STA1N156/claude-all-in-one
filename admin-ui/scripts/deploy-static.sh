#!/usr/bin/env bash
# 把 admin-ui/dist 发布到 139 的独立前端站(nginx :38980),不重启任何服务。
#   发布:  bun run build && scripts/deploy-static.sh [版本名]
#   列表:  scripts/deploy-static.sh --list
#   回滚:  scripts/deploy-static.sh --rollback <版本名>
# 服务器布局:/srv/caio-admin/releases/<版本>/admin/...,current -> releases/<版本>(原子换软链);保留最近 10 版。
set -euo pipefail
HOST=${CAIO_UI_HOST:-vultr}
ROOT=/srv/caio-admin
cd "$(dirname "$0")/.."

switch_to() { # $1=版本名
  ssh "$HOST" "set -e; test -f $ROOT/releases/$1/admin/index.html; ln -sfn releases/$1 $ROOT/current.tmp; mv -Tf $ROOT/current.tmp $ROOT/current; readlink $ROOT/current"
}

case "${1:-}" in
  --list) ssh "$HOST" "echo current: \$(readlink $ROOT/current); ls -1t $ROOT/releases"; exit 0 ;;
  --rollback) switch_to "${2:?用法: --rollback <版本名>}"; exit 0 ;;
esac

tag=${1:-ui-$(date +%Y%m%d-%H%M%S)}
[[ "$tag" =~ ^[A-Za-z0-9._-]+$ ]] || { echo "版本名只能含字母数字._-"; exit 1; }
test -f dist/index.html || { echo "dist/index.html 不存在,先 bun run build"; exit 1; }
grep -q '"/admin/assets/' dist/index.html || { echo "dist/index.html 不是默认 /admin/ 构建（可能是代理子路径包），已拒绝发布"; exit 1; }
grep -q 'name="caio-auth-mode" content="direct"' dist/index.html || { echo "dist/index.html 不是 direct 鉴权模式构建（可能是 proxy IAP 包），已拒绝发布"; exit 1; }

tar czf - -C dist . | ssh "$HOST" "set -e; test ! -e $ROOT/releases/$tag || { echo '版本已存在: $tag'; exit 1; }; d=$ROOT/releases/$tag/admin; mkdir -p \$d; tar xzf - --no-same-owner -C \$d; chmod -R a+rX $ROOT/releases/$tag"
switch_to "$tag"

# 清理:保留最近 10 版,当前指向的版本永不删除。
ssh "$HOST" "cur=\$(basename \$(readlink $ROOT/current)); cd $ROOT/releases && ls -1t | grep -vx \"\$cur\" | tail -n +10 | xargs -r rm -rf"

# 验证:线上首页引用的入口脚本必须等于本地 dist 的。
want=$(grep -oE 'assets/index-[A-Za-z0-9_-]+\.js' dist/index.html | head -1)
got=$(ssh "$HOST" "curl -s http://127.0.0.1:38980/admin/" | grep -oE 'assets/index-[A-Za-z0-9_-]+\.js' | head -1)
code=$(ssh "$HOST" "curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:38980/admin/$want")
if [[ "$want" == "$got" && "$code" == 200 ]]; then echo "OK 已发布 $tag ($want)"; else echo "验证失败: want=$want got=$got asset=$code"; exit 1; fi
