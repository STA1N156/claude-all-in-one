package ids

import (
	"regexp"
	"testing"
)

func TestAgentSessionIDMatchesCaptures(t *testing.T) {
	if AgentSessionID != "-3750763034362895579" {
		t.Fatalf("got %s", AgentSessionID)
	}
}

func TestSessionIDSignedFormatting(t *testing.T) {
	// "a" 的 FNV-1a64 = 0xaf63dc4c8601ec8c,最高位为 1 → 负数
	if got := SessionID("a"); got != "-5808556873153909620" {
		t.Fatalf("got %s", got)
	}
}

func TestUUIDShape(t *testing.T) {
	re := regexp.MustCompile(`^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$`)
	for i := 0; i < 100; i++ {
		if u := UUID(); !re.MatchString(u) {
			t.Fatalf("bad uuid %s", u)
		}
	}
}

func TestAgentRequestID(t *testing.T) {
	got := AgentRequestID("c", 1794912784498, "t", 1)
	if got != "agent/c/1794912784498/t/1" {
		t.Fatal(got)
	}
}
