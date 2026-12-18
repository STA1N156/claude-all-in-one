package agent

import (
	"math"
	"testing"
	"time"
)

// 每一步的停顿:都在区间内、单峰(中位数附近远比两端密)、几乎不重复。
func TestPaceDistIsBoundedLogNormal(t *testing.T) {
	for step, p := range paceTable {
		const n = 4000
		var lnSum float64
		near, far := 0, 0
		seen := map[time.Duration]bool{}
		for i := 0; i < n; i++ {
			v := p.draw()
			if v < p.lo || v > p.hi {
				t.Fatalf("第 %d 步抽到 %v,越出 [%v, %v]", step, v, p.lo, p.hi)
			}
			l := math.Log(float64(v) / float64(p.median))
			lnSum += l
			if math.Abs(l) < 0.4*p.sigma { // 正态:约 31%
				near++
			}
			if math.Abs(l) > 1.6*p.sigma { // 正态:约 11%(均匀分布两者差不多)
				far++
			}
			seen[v] = true
		}
		if mean := lnSum / n; math.Abs(mean) > 0.15 {
			t.Errorf("第 %d 步 ln 均值偏离中位数 %.3f", step, mean)
		}
		if near < 2*far {
			t.Errorf("第 %d 步不像单峰:近 %d / 远 %d", step, near, far)
		}
		if len(seen) < n*9/10 {
			t.Errorf("第 %d 步重复值太多:%d/%d", step, len(seen), n)
		}
	}
}
