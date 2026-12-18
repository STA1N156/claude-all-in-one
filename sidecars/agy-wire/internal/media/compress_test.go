package media

import (
	"encoding/base64"
	"bytes"
	"image"
	"image/color"
	"image/png"
	"os"
	"testing"
)

// 2026-12-05 真 agy 1.5.23 抓包:合成测试图 3200×2400 PNG(26,424B)上行变为 2000×1500 PNG(59,313B)。
// 同一 Go 提交(298f53e483)的 png/flate + nfnt Lanczos3 应得到逐字节相同的结果。
func TestMatchesAgy1523Golden(t *testing.T) {
	in, err := os.ReadFile("testdata/agy1523_in_3200x2400.png")
	if err != nil {
		t.Fatal(err)
	}
	want, err := os.ReadFile("testdata/agy1523_out_2000x1500.png")
	if err != nil {
		t.Fatal(err)
	}
	got, mime := Compress("image/png", in, Default)
	if mime != "image/png" {
		t.Fatalf("mime = %s", mime)
	}
	if !bytes.Equal(got, want) {
		cfg, _ := png.DecodeConfig(bytes.NewReader(got))
		t.Fatalf("与真 agy 不一致: got %d B %dx%d, want %d B", len(got), cfg.Width, cfg.Height, len(want))
	}
}

func encodePNG(t *testing.T, img image.Image) []byte {
	t.Helper()
	var b bytes.Buffer
	if err := png.Encode(&b, img); err != nil {
		t.Fatal(err)
	}
	return b.Bytes()
}

func TestSmallImageUntouched(t *testing.T) {
	in := encodePNG(t, image.NewNRGBA(image.Rect(0, 0, 800, 600)))
	got, mime := Compress("image/png", in, Default)
	if mime != "image/png" || !bytes.Equal(got, in) {
		t.Fatal("小图不应改动")
	}
	if got, m := Compress("text/plain", []byte("x"), Default); m != "text/plain" || string(got) != "x" {
		t.Fatal("非图片原样返回")
	}
	if got, m := Compress("image/png", []byte("not an image"), Default); m != "image/png" || string(got) != "not an image" {
		t.Fatal("解不开的图原样返回")
	}
}

func TestPortraitKeepsAspect(t *testing.T) {
	in := encodePNG(t, image.NewNRGBA(image.Rect(0, 0, 1000, 4000)))
	got, _ := Compress("image/png", in, Default)
	c, _, err := image.DecodeConfig(bytes.NewReader(got))
	if err != nil {
		t.Fatal(err)
	}
	if c.Width != 500 || c.Height != 2000 {
		t.Fatalf("竖图应缩成 500×2000, got %dx%d", c.Width, c.Height)
	}
}

// 大的不透明 PNG(≥128KiB)没超边时,转 JPEG 且足够小就换成 JPEG;带透明的不转。
func TestLargeOpaquePNGTranscodesToJPEG(t *testing.T) {
	img := image.NewRGBA(image.Rect(0, 0, 1500, 1500))
	for y := 0; y < 1500; y++ {
		for x := 0; x < 1500; x++ {
			h := uint32(x*73856093) ^ uint32(y*19349663)
			h ^= h >> 13
			h *= 0x5bd1e995
			// 平滑底色 + 少量噪声:PNG 压不动(>128KiB),JPEG 能明显更小
			img.Set(x, y, color.RGBA{uint8(x/6) + uint8(h&15), uint8(y/6) + uint8(h>>8&15), uint8((x+y)/12) + uint8(h>>16&15), 255})
		}
	}
	in := encodePNG(t, img)
	if len(in) < Default.TranscodeMinBytes {
		t.Fatalf("测试图太小 %d", len(in))
	}
	got, mime := Compress("image/png", in, Default)
	if mime != "image/jpeg" || len(got) > len(in)/4*3 {
		t.Fatalf("应转 JPEG 且更小: mime=%s %d→%d", mime, len(in), len(got))
	}
	nr := image.NewNRGBA(img.Rect)
	for i := range nr.Pix {
		nr.Pix[i] = img.Pix[i]
		if i%4 == 3 {
			nr.Pix[i] = 128
		}
	}
	in2 := encodePNG(t, nr)
	if _, mime := Compress("image/png", in2, Default); mime != "image/png" {
		t.Fatal("带透明的 PNG 不应转 JPEG")
	}
}

func TestCompressBase64Cache(t *testing.T) {
	in, _ := os.ReadFile("testdata/agy1523_in_3200x2400.png")
	want, _ := os.ReadFile("testdata/agy1523_out_2000x1500.png")
	b64 := encodeB64(in)
	for i := 0; i < 2; i++ {
		m, d := CompressBase64("image/png", b64)
		if m != "image/png" || d != encodeB64(want) {
			t.Fatalf("第 %d 次结果不对", i+1)
		}
	}
	if m, d := CompressBase64("image/png", "!!!"); m != "image/png" || d != "!!!" {
		t.Fatal("base64 坏的原样返回")
	}
}

func encodeB64(b []byte) string { return base64.StdEncoding.EncodeToString(b) }

func TestCacheBoundedAndPassthroughStoresNoData(t *testing.T) {
	for i := 0; i < cacheMax+10; i++ {
		CompressBase64("image/png", base64.StdEncoding.EncodeToString([]byte{byte(i), byte(i >> 8), 'x'}))
	}
	cache.Lock()
	n, b := len(cache.m), cache.bytes
	for _, c := range cache.m {
		if c.same && c.data != "" {
			t.Error("不需要改动的结果不应存数据")
		}
	}
	cache.Unlock()
	if n > cacheMax || b > cacheMaxBytes {
		t.Fatalf("缓存超限: %d 条 %d 字节", n, b)
	}
}
