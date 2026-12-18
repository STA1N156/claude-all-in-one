package agent

import (
	"context"
	"log"
	"os"
	"path/filepath"
)

// fetchConfig 403 退路(2026-12-13 官方 1.5.30 PRO 号抓包;12-09 的 1.5.27 PRO 留档同样)。
//
// 号池令牌是 IDE OAuth 客户端签发的,授权范围里没有 `https://www.googleapis.com/auth/aicode`
// (tokeninfo 实查:cloud-platform / userinfo.* / cclog / experimentsandconfigs),而 fetchConfig 打的是
// aicode.googleapis.com,于是恒回 403 PERMISSION_DENIED / ACCESS_TOKEN_SCOPE_INSUFFICIENT。
// 官方 agy 拿着这种令牌时:
//   - 启动只发 **1 份** fetchConfig(1.6.0 正常回 200 的号也只发 1 份);
//   - 之后 60s 节拍上改发 listExperiments(请求体与启动那次相同),fetchConfig 不再周期发
//     (420s 空闲样本:7 拍全是 listExperiments,间隔 60.000s,fetchConfig 0 次);
//   - 目录刷新照旧跟在节拍上(第 6 拍 listExperiments 之后 0.6s / 1.7s 成对刷新)。
// agy-wire 以前不看回码,每拍都发 fetchConfig,线上这类号每分钟一个 403,和官方对不上。
//
// 403 记进账号 HOME 里的标记文件(只在本机,谷歌看不到),下次起进程就知道启动只发 1 份;
// 哪次 fetchConfig 回 200(换了带 aicode 授权的令牌)就清掉标记、节拍改回 fetchConfig。
const cfgForbiddenMarker = ".wire-fetchconfig-403"

func (d *Daemon) cfgMarkerPath() string {
	return filepath.Join(d.home, ".gemini", "antigravity-cli", cfgForbiddenMarker)
}

// loadCfgForbidden 进程起来时读上次留下的 403 标记。
func (d *Daemon) loadCfgForbidden() {
	if d.home == "" {
		return
	}
	if _, err := os.Stat(d.cfgMarkerPath()); err == nil {
		d.ctrl.cfgForbidden.Store(true)
		log.Printf("上次 fetchConfig 回 403(令牌缺 aicode 授权):启动只发 1 份,节拍发 listExperiments")
	}
}

// fetchConfig 发一次 fetchConfig,按回码切换 403 退路(网络错误、5xx 不改状态)。
func (d *Daemon) fetchConfig(ctx context.Context) {
	_, code, err := d.controlCall(ctx, "GET", fetchConfigURL, nil, true)
	if err != nil {
		return
	}
	switch code {
	case 403:
		d.setCfgForbidden(true)
	case 200:
		d.setCfgForbidden(false)
	}
}

func (d *Daemon) setCfgForbidden(v bool) {
	if d.ctrl.cfgForbidden.Swap(v) == v {
		return
	}
	if v {
		log.Printf("fetchConfig 回 403(令牌缺 aicode 授权):按官方改为每拍发 listExperiments")
	} else {
		log.Printf("fetchConfig 恢复 200:节拍改回 fetchConfig")
	}
	if d.home == "" {
		return
	}
	p := d.cfgMarkerPath()
	if !v {
		if err := os.Remove(p); err != nil && !os.IsNotExist(err) {
			log.Printf("清除 fetchConfig 403 标记失败: %v", err)
		}
		return
	}
	if err := os.MkdirAll(filepath.Dir(p), 0o700); err != nil {
		log.Printf("写 fetchConfig 403 标记失败: %v", err)
		return
	}
	if err := os.WriteFile(p, []byte("403\n"), 0o600); err != nil {
		log.Printf("写 fetchConfig 403 标记失败: %v", err)
	}
}

// startupConfigCount 启动序列末尾发几份 fetchConfig:1.6.0 正常与 403 退路都为 1 份。
func (d *Daemon) startupConfigCount() int {
	return 1
}

// beatCall 60s 节拍上发的请求:正常 fetchConfig;403 退路下 listExperiments。
func (d *Daemon) beatCall(ctx context.Context) {
	if d.ctrl.cfgForbidden.Load() {
		_, _, _ = d.controlCall(ctx, "POST", Endpoint+"/v1internal:listExperiments", []byte(`{"project":"`+Project+`"}`), true)
		return
	}
	d.fetchConfig(ctx)
}
