package live

import (
	"bytes"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"hash/crc32"
	"image"
	"image/jpeg"
	"image/png"
	"testing"

	"github.com/ronhuafeng/llm-go/codexsdk/protocolv2"
)

func TestImagePayloadRequiresBoundedCompletePNG(t *testing.T) {
	var pngBytes, jpegBytes bytes.Buffer
	canvas := image.NewRGBA(image.Rect(0, 0, 2, 2))
	if err := png.Encode(&pngBytes, canvas); err != nil {
		t.Fatal(err)
	}
	if err := jpeg.Encode(&jpegBytes, canvas, nil); err != nil {
		t.Fatal(err)
	}
	valid := pngBytes.Bytes()
	oversized := append([]byte(nil), valid...)
	binary.BigEndian.PutUint32(oversized[16:20], 100000)
	binary.BigEndian.PutUint32(oversized[20:24], 100000)
	binary.BigEndian.PutUint32(oversized[29:33], crc32.ChecksumIEEE(oversized[12:29]))
	if _, err := imagePayload(base64.StdEncoding.EncodeToString(valid)); err != nil {
		t.Fatal(err)
	}
	for _, bad := range [][]byte{nil, jpegBytes.Bytes(), valid[:len(valid)/2], oversized} {
		if _, err := imagePayload(base64.StdEncoding.EncodeToString(bad)); err == nil {
			t.Fatal("invalid or unbounded PNG accepted")
		}
	}
}

func TestSDKImageResultProjectsOnlyInlineString(t *testing.T) {
	for name, tc := range map[string]struct{ fields, want string }{
		"inline":         {fields: `"result":"cGl4ZWxz"`, want: "cGl4ZWxz"},
		"file":           {fields: `"fileId":"opaque-file-id"`},
		"file_with_null": {fields: `"fileId":"opaque-file-id","result":null`},
	} {
		t.Run(name, func(t *testing.T) {
			var item protocolv2.ThreadItem
			if err := json.Unmarshal([]byte(`{"type":"imageGeneration","id":"img","status":"completed",`+tc.fields+`}`), &item); err != nil {
				t.Fatal(err)
			}
			image, ok := item.AsImageGeneration()
			if !ok {
				t.Fatal("expected decoded image generation item")
			}
			if got := inlineImageResult(image.Result); got != tc.want {
				t.Fatalf("inline result = %q, want %q", got, tc.want)
			}
		})
	}
}
