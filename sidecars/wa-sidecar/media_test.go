package main

import (
	"bufio"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waE2E"
)

func exchangeMedia(t *testing.T, s *sidecar, request string) rpcResponse {
	t.Helper()
	server, client := net.Pipe()
	defer client.Close()
	go s.serveConn(server)
	if err := client.SetDeadline(time.Now().Add(2 * time.Second)); err != nil {
		t.Fatal(err)
	}
	if _, err := client.Write([]byte(request + "\n")); err != nil {
		t.Fatal(err)
	}
	line, err := bufio.NewReader(client).ReadBytes('\n')
	if err != nil {
		t.Fatal(err)
	}
	var response rpcResponse
	if err := json.Unmarshal(line, &response); err != nil {
		t.Fatal(err)
	}
	return response
}

func mediaRequest(chat, id string, max int64) string {
	return fmt.Sprintf(`{"version":1,"request_id":"media","op":"download_media","params":{"chat_jid":%q,"message_id":%q,"max_bytes":%d}}`, chat, id, max)
}

func testEntry(size uint64, fileName string) mediaEntry {
	return mediaEntry{part: &waE2E.DocumentMessage{Mimetype: strptr("application/pdf"), FileLength: uint64ptr(size), FileName: strptr(fileName)}, mimeType: "application/pdf", fileName: fileName, size: size}
}

func TestDownloadMediaRejectsOversizeBeforeFetch(t *testing.T) {
	chat, id := "15551234567@s.whatsapp.net", "document-1"
	cache := newMediaCache()
	cache.insert(mediaKey(chat, id), testEntry(9*1024*1024, "report.pdf"), time.Now())
	called := false
	response := exchangeMedia(t, &sidecar{media: cache, downloadMedia: func(context.Context, whatsmeow.DownloadableMessage) ([]byte, error) {
		called = true
		return nil, nil
	}}, mediaRequest(chat, id, 8*1024*1024))
	if response.OK || response.Error == nil || response.Error.Kind != "TooLarge" {
		t.Fatalf("response = %+v, want TooLarge", response)
	}
	if called {
		t.Fatal("downloader was called for declared oversize media")
	}
}

func TestDownloadMediaUnknownOrExpiredMessageIsUnavailable(t *testing.T) {
	chat, id := "15551234567@s.whatsapp.net", "document-1"
	request := mediaRequest(chat, id, 1024)
	assertUnavailable := func(s *sidecar) {
		t.Helper()
		response := exchangeMedia(t, s, request)
		if response.OK || response.Error == nil || response.Error.Kind != "Unavailable" || response.Error.Message != unavailableMediaMessage {
			t.Fatalf("response = %+v, want unavailable resend error", response)
		}
	}
	assertUnavailable(&sidecar{media: newMediaCache()})
	expired := newMediaCache()
	expired.insert(mediaKey(chat, id), testEntry(1, "old.pdf"), time.Now().Add(-mediaMaxAge-time.Second))
	assertUnavailable(&sidecar{media: expired})

	evicted := newMediaCache()
	for i := range mediaCacheLimit + 1 {
		evicted.insert(mediaKey(chat, fmt.Sprintf("id-%d", i)), testEntry(1, "x.pdf"), time.Now())
	}
	assertUnavailable(&sidecar{media: evicted, downloadMedia: func(context.Context, whatsmeow.DownloadableMessage) ([]byte, error) {
		t.Fatal("downloader called for evicted media")
		return nil, nil
	}})
}

func TestMediaCacheRetainsSupportedPartsAndBoundsAge(t *testing.T) {
	cache := newMediaCache()
	now := time.Now()
	cache.insert("old", testEntry(1, "old.pdf"), now.Add(-mediaMaxAge-time.Second))
	if cache.len() != 0 {
		t.Fatal("expired media was retained")
	}
	for i := range mediaCacheLimit + 1 {
		cache.insert(fmt.Sprintf("key-%d", i), testEntry(1, "x.pdf"), now)
	}
	if cache.len() != mediaCacheLimit {
		t.Fatalf("cache size = %d, want %d", cache.len(), mediaCacheLimit)
	}
	if _, state := cache.get("key-0", now); state != mediaMissing {
		t.Fatalf("oldest cache item state = %v", state)
	}
	for _, message := range []*waE2E.Message{
		{ImageMessage: &waE2E.ImageMessage{}}, {DocumentMessage: &waE2E.DocumentMessage{}},
		{VideoMessage: &waE2E.VideoMessage{}}, {AudioMessage: &waE2E.AudioMessage{}},
		{StickerMessage: &waE2E.StickerMessage{}},
	} {
		if _, ok := retainedMedia(message); !ok {
			t.Fatalf("supported media was not retained: %+v", message)
		}
	}
}

func TestDownloadMediaWritesPrivateFileWithOpaqueName(t *testing.T) {
	t.Setenv("AUGMENTAGENT_WA_STORE", filepath.Join(t.TempDir(), "store.db"))
	chat, id := "15551234567@s.whatsapp.net", "document-1"
	cache := newMediaCache()
	cache.insert(mediaKey(chat, id), testEntry(0, "../x"), time.Now())
	bytes := []byte("synthetic document")
	s := &sidecar{media: cache, downloadMedia: func(context.Context, whatsmeow.DownloadableMessage) ([]byte, error) {
		return bytes, nil
	}}
	response := exchangeMedia(t, s, mediaRequest(chat, id, 1024))
	if !response.OK {
		t.Fatalf("download failed: %+v", response)
	}
	result := response.Result.(map[string]interface{})
	path := result["path"].(string)
	sum := sha256.Sum256(bytes)
	hash := hex.EncodeToString(sum[:])
	if filepath.Base(path) != hash+".pdf" || strings.Contains(path, "..") {
		t.Fatalf("path = %q, want opaque content hash", path)
	}
	if result["file_name"] != "../x" || result["sha256"] != hash || result["size"] != float64(len(bytes)) {
		t.Fatalf("result = %+v", result)
	}
	if filepath.Dir(path) != filepath.Join(filepath.Dir(storePath()), "media") {
		t.Fatalf("path = %q is not store-adjacent", path)
	}
	got, err := os.ReadFile(path)
	if err != nil || string(got) != string(bytes) {
		t.Fatalf("file = %q, %v", got, err)
	}
	info, err := os.Stat(path)
	if err != nil || info.Mode().Perm() != 0600 {
		t.Fatalf("file mode = %v, %v", info.Mode(), err)
	}
}
