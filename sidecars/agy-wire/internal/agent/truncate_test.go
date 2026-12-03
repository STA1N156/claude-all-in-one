package agent

import (
	"encoding/json"
	"os"
	"strings"
	"testing"
)

// 真 agy 1.5.9 的截断输出(golden run3,实验号 + 自造测试内容):ASCII / 中文 / emoji / 阈值两侧。
func TestTruncateToolOutputMatchesGolden(t *testing.T) {
	raw, err := os.ReadFile("testdata/trunc_golden.json")
	if err != nil {
		t.Fatal(err)
	}
	var cases []struct{ Name, Full, URL, Want string }
	if err := json.Unmarshal(raw, &cases); err != nil {
		t.Fatal(err)
	}
	if len(cases) != 9 {
		t.Fatalf("golden 用例数 %d != 9", len(cases))
	}
	for _, c := range cases {
		got, _ := truncateToolOutput(c.Full, c.URL)
		if got != c.Want {
			t.Errorf("%s: 与 agy 不一致 (len got=%d want=%d)", c.Name, len(got), len(c.Want))
		}
	}
}

func TestTruncateToolOutputThreshold(t *testing.T) {
	url := toolOutputURL("/h", "c", 2)
	if url != "file:///h/.gemini/antigravity-cli/brain/c/.system_generated/steps/2/output.txt" {
		t.Fatalf("路径形状不对: %s", url)
	}
	at := strings.Repeat("a", toolOutputLimit)
	if got, tr := truncateToolOutput(at, url); tr || got != at {
		t.Fatal("恰好 10240 字节不应截断")
	}
	over := at + "b"
	got, tr := truncateToolOutput(over, url)
	if !tr || len(got) > toolOutputLimit {
		t.Fatalf("10241 字节应截断且结果不超过 10240, got len=%d", len(got))
	}
}
