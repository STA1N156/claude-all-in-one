// Package media 复刻 agy 上行前对用户图片的压缩(google3 jetski cortex/utils/media.CompressMedia)。
//
// 依据:agy 1.5.23 反汇编(2026-12-05)+ 真机抓包(3200×2400 PNG 26,424B → 2000×1500 PNG 59,313B,
// agent 与标题请求同一份)。默认参数取二进制内嵌的 CompressConfig 默认值:
// maxBytes=5,242,880(按 base64 后长度比)、maxSide=2000、JPEG quality=85、transcodeMinBytes=131,072。
//
// 流程(与反汇编逐分支对应):
//  1. 只处理 image/*;DecodeConfig 失败、宽高 ≤0、任一边 >32768、像素 >1 亿 → 原样。
//  2. oversize = 任一边 > maxSide;tooBig = base64 长度 > maxBytes;pngLarge = 格式 png 且 transcodeMin>0
//     且原始字节数 ≥ transcodeMin。三者都不成立 → 原样。
//  3. 没超边但 pngLarge:不透明图先试 JPEG(≤ 原大小 3/4 才算更小),base64 不超 maxBytes 就用它;
//     否则若不 tooBig → 原样。
//  4. 目标边长:oversize → maxSide;否则 max(宽,高)×sqrt(maxBytes/base64长度),下限 256。
//  5. 循环:nfnt/resize Lanczos3 缩到目标边长(长边 = 目标,短边按比例截断)→ 按**原 MIME** 重新编码:
//     png → 标准库默认 png 编码,结果 ≥ transcodeMin 时不透明图再试 JPEG;jpeg → JPEG(quality);
//     tiff/tif → tiff;其他(gif/webp…)→ JPEG。base64 仍超 maxBytes 且边长 >256 → 边长 ×3/4 再来。
package media

import (
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"image"
	_ "image/gif" // 与 agy 相同的可解码格式:png/jpeg/gif/webp/tiff
	"image/jpeg"
	"image/png"
	"math"
	"strings"
	"sync"

	"github.com/nfnt/resize"
	"golang.org/x/image/tiff"
	_ "golang.org/x/image/webp"
)

// Config 对应 agy 的 CompressConfig。
type Config struct {
	MaxBytes          int // 按 base64 后长度比较
	MaxSide           int
	JPEGQuality       int
	TranscodeMinBytes int
}

// Default 是 agy 1.5.23 内嵌默认值(静态 + 真机样本证实 maxSide=2000,不是发布说明里的 2576)。
var Default = Config{MaxBytes: 5 << 20, MaxSide: 2000, JPEGQuality: 85, TranscodeMinBytes: 128 << 10}

var decodeSem = make(chan struct{}, 4)

const (
	minSide     = 256
	maxDim      = 32768
	maxPixels   = 100_000_000
	mimeJPEG    = "image/jpeg"
	mimeTIFF    = "image/tiff"
	cacheMax      = 64
	cacheMaxBytes = 64 << 20 // 缓存里压缩结果(base64)的总字节上限
	cacheKeyLen   = 16
)

// Compress 按 cfg 处理一张图(data 为原始字节)。返回新字节、新 MIME;不需要处理时原样返回。
func Compress(mime string, data []byte, cfg Config) ([]byte, string) {
	return compress(mime, data, cfg, false)
}

// compress:held=true 表示调用方已占了 decodeSem(CompressBase64 在 base64 解码前就占位,压低并发内存峰值)。
func compress(mime string, data []byte, cfg Config, held bool) ([]byte, string) {
	if !strings.HasPrefix(mime, "image/") {
		return data, mime
	}
	ic, format, err := image.DecodeConfig(bytes.NewReader(data))
	if err != nil || !boundsOK(ic.Width, ic.Height) {
		return data, mime
	}
	oversize := ic.Width > cfg.MaxSide || ic.Height > cfg.MaxSide
	b64 := base64.StdEncoding.EncodedLen(len(data))
	tooBig := cfg.MaxBytes < b64
	pngLarge := format == "png" && cfg.TranscodeMinBytes > 0 && cfg.TranscodeMinBytes <= len(data)
	if !oversize && !tooBig && !pngLarge {
		return data, mime
	}
	// 同 agy(media.init 建容量 4 的通道,withDecodedImagePrechecked 解码前占位、处理完释放):
	// 全进程同时最多 4 张图在解码/缩放,防大图并发把内存和 CPU 打满。
	if !held {
		decodeSem <- struct{}{}
		defer func() { <-decodeSem }()
	}
	img, _, err := image.Decode(bytes.NewReader(data))
	if err != nil {
		return data, mime
	}
	var side int
	switch {
	case oversize:
		side = cfg.MaxSide
	default:
		if pngLarge {
			if j, ok := smallerAsJPEG(img, len(data), cfg.JPEGQuality); ok && base64.StdEncoding.EncodedLen(len(j)) <= cfg.MaxBytes {
				return j, mimeJPEG
			}
		}
		if !tooBig {
			return data, mime
		}
		side = scaledSide(ic.Width, ic.Height, cfg.MaxBytes, b64)
	}
	for {
		out, outMime, err := encode(resizeToMaxSide(img, side), mime, cfg)
		if err != nil {
			return data, mime
		}
		if base64.StdEncoding.EncodedLen(len(out)) > cfg.MaxBytes && side > minSide {
			side = side * 3 / 4
			continue
		}
		return out, outMime
	}
}

func boundsOK(w, h int) bool {
	return w > 0 && h > 0 && w <= maxDim && h <= maxDim && w*h <= maxPixels
}

// scaledSide:没超边但 base64 超 maxBytes 时,按面积比例估一个目标长边,下限 256。
func scaledSide(w, h, maxBytes, b64 int) int {
	s := int(float64(max(w, h)) * math.Sqrt(float64(maxBytes)/float64(b64)))
	return max(s, minSide)
}

// resizeToMaxSide:两边都不超就原图;否则长边 = maxSide,短边 = maxSide×短/长 截断。
func resizeToMaxSide(img image.Image, maxSide int) image.Image {
	b := img.Bounds()
	w, h := b.Dx(), b.Dy()
	if maxSide >= w && maxSide >= h {
		return img
	}
	if h < w {
		return resize.Resize(uint(maxSide), uint(float64(maxSide)*float64(h)/float64(w)), img, resize.Lanczos3)
	}
	return resize.Resize(uint(float64(maxSide)*float64(w)/float64(h)), uint(maxSide), img, resize.Lanczos3)
}

func encode(img image.Image, mime string, cfg Config) ([]byte, string, error) {
	var buf bytes.Buffer
	switch mime {
	case "image/png":
		if err := (&png.Encoder{}).Encode(&buf, img); err != nil {
			return nil, "", err
		}
		if cfg.TranscodeMinBytes > 0 && cfg.TranscodeMinBytes <= buf.Len() {
			if j, ok := smallerAsJPEG(img, buf.Len(), cfg.JPEGQuality); ok {
				return j, mimeJPEG, nil
			}
		}
		return buf.Bytes(), mime, nil
	case mimeJPEG:
		err := jpeg.Encode(&buf, img, &jpeg.Options{Quality: cfg.JPEGQuality})
		return buf.Bytes(), mime, err
	case mimeTIFF, "image/tif":
		err := tiff.Encode(&buf, img, nil)
		return buf.Bytes(), mimeTIFF, err
	default:
		err := jpeg.Encode(&buf, img, &jpeg.Options{Quality: cfg.JPEGQuality})
		return buf.Bytes(), mimeJPEG, err
	}
}

// smallerAsJPEG:只对不透明图转 JPEG,且结果 ≤ ref/4×3 才算更小。
func smallerAsJPEG(img image.Image, ref, quality int) ([]byte, bool) {
	op, ok := img.(interface{ Opaque() bool })
	if !ok || !op.Opaque() {
		return nil, false
	}
	var buf bytes.Buffer
	if err := jpeg.Encode(&buf, img, &jpeg.Options{Quality: quality}); err != nil {
		return nil, false
	}
	if ref/4*3 < buf.Len() {
		return nil, false
	}
	return buf.Bytes(), true
}

// 同一张图在重建对话时会被反复处理(Lanczos3 对大图要几百毫秒),按原图哈希缓存最近的结果。
var cache = struct {
	sync.Mutex
	m     map[[cacheKeyLen]byte]cached
	order [][cacheKeyLen]byte
	bytes int
}{m: map[[cacheKeyLen]byte]cached{}}

// cached:same=true 表示不需要改动(只记结论,不存数据,原图照用调用方手里的那份)。
type cached struct {
	data, mime string
	same       bool
}

// CompressBase64 处理 base64 形式的图片(InlineData),返回新的 MIME 与 base64。解码失败原样返回。
func CompressBase64(mime, b64 string) (string, string) {
	h := sha256.New() // 增量哈希,不为大图再拼一份副本
	h.Write([]byte(mime))
	h.Write([]byte{0})
	h.Write([]byte(b64))
	var key [cacheKeyLen]byte
	copy(key[:], h.Sum(nil))
	cache.Lock()
	if c, ok := cache.m[key]; ok {
		cache.Unlock()
		if c.same {
			return mime, b64
		}
		return c.mime, c.data
	}
	cache.Unlock()
	if !strings.HasPrefix(mime, "image/") {
		return mime, b64
	}
	// 缓存未命中:先占并发名额再解 base64,同时最多 4 张图的原始字节在内存里
	decodeSem <- struct{}{}
	defer func() { <-decodeSem }()
	raw, err := base64.StdEncoding.DecodeString(b64)
	if err != nil {
		return mime, b64
	}
	out, outMime := compress(mime, raw, Default, true)
	res := cached{mime: mime, same: true}
	if outMime != mime || !bytes.Equal(out, raw) {
		res = cached{mime: outMime, data: base64.StdEncoding.EncodeToString(out)}
	}
	cachePut(key, res)
	if res.same {
		return mime, b64
	}
	return res.mime, res.data
}

func cachePut(key [cacheKeyLen]byte, res cached) {
	if len(res.data) > cacheMaxBytes/4 {
		return // 单个结果过大不缓存
	}
	cache.Lock()
	defer cache.Unlock()
	if _, ok := cache.m[key]; ok {
		return
	}
	for len(cache.order) > 0 && (len(cache.order) >= cacheMax || cache.bytes+len(res.data) > cacheMaxBytes) {
		old := cache.order[0]
		cache.bytes -= len(cache.m[old].data)
		delete(cache.m, old)
		cache.order = cache.order[1:]
	}
	cache.order = append(cache.order, key)
	cache.m[key] = res
	cache.bytes += len(res.data)
}
