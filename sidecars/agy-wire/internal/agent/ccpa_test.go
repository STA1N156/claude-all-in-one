package agent

import (
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"encoding/hex"
	"io"
	"os"
	"testing"
)

func TestGenerateGzipMatchesOfficial160(t *testing.T) {
	body, err := os.ReadFile("testdata/gzip_checkpoint_160.json")
	if err != nil {
		t.Fatal(err)
	}
	if len(body) != 1095 {
		t.Fatalf("官方样本原文长度 = %d,应为 1095", len(body))
	}
	compressed, err := gzipGenerateBody(body)
	if err != nil {
		t.Fatal(err)
	}
	sum := sha256.Sum256(compressed)
	if len(compressed) != 724 || hex.EncodeToString(sum[:]) != "8d17fb3055f4ed33c53382162b15825cd0f08c427c342ae5d8d79491decbeede" {
		t.Fatalf("gzip 与官方样本不一致: len=%d sha256=%x", len(compressed), sum)
	}
	if got := hex.EncodeToString(compressed[:20]); got != "1f8b08000000000000ff8494cd8a244510c75f25" {
		t.Fatalf("gzip 头 = %s", got)
	}
	zr, err := gzip.NewReader(bytes.NewReader(compressed))
	if err != nil {
		t.Fatal(err)
	}
	plain, err := io.ReadAll(zr)
	if err != nil {
		t.Fatal(err)
	}
	if err := zr.Close(); err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(plain, body) {
		t.Fatal("gzip 解压后原文发生变化")
	}
}

func TestThirdPartyQuotaIsNotRetryable(t *testing.T) {
	e := &APIError{HTTPStatus: 429, Status: "RESOURCE_EXHAUSTED", Message: "Third-party quota reached"}
	if e.Retryable() {
		t.Fatal("third-party quota reached 是硬额度耗尽,不应重试")
	}
	e = &APIError{HTTPStatus: 429, Status: "RESOURCE_EXHAUSTED", Message: "Resource has been exhausted", Raw: `{"error":{"message":"Third-party quota reached"}}`}
	if e.Retryable() {
		t.Fatal("结构化 reason 缺失时,原始文本中的 third-party quota reached 也不应重试")
	}
}

func TestThirdPartyQuotaTextOn503IsRetryable(t *testing.T) {
	e := &APIError{HTTPStatus: 503, Status: "UNAVAILABLE", Message: "temporary upstream failure", Raw: `{"error":{"message":"Third-party quota reached"}}`}
	if !e.Retryable() {
		t.Fatal("503 即使错误体含 third-party quota reached 也应按瞬时故障重试")
	}
}
