package main

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"os"
	"testing"
	"time"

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

func TestMediaCacheEvictsOver500AndOlderThan48h(t *testing.T) {
	cache := newMediaCache()
	now := time.Now()
	cache.insert("old", &waE2E.ImageMessage{}, now.Add(-48*time.Hour-time.Second))
	if cache.len() != 0 {
		t.Fatal("expired image was retained")
	}
	for i := range 501 {
		cache.insert(fmt.Sprintf("key-%d", i), &waE2E.ImageMessage{}, now)
	}
	if cache.len() != 500 {
		t.Fatalf("cache size = %d, want 500", cache.len())
	}
	if _, state := cache.get("key-0", now); state != mediaMissing {
		t.Fatalf("oldest cache item state = %v", state)
	}
}

func TestDownloadMediaMissKinds(t *testing.T) {
	key := "15551234567@s.whatsapp.net|image-1"
	request := `{"version":1,"request_id":"media","op":"download_media","params":{"key":"` + key + `"}}`
	assertKind := func(t *testing.T, s *sidecar, want string) {
		t.Helper()
		response := exchangeMedia(t, s, request)
		if response.OK || response.Error == nil || response.Error.Kind != want {
			t.Fatalf("error = %+v, want %s", response, want)
		}
	}
	assertKind(t, &sidecar{media: newMediaCache()}, "NotCached")

	expired := newMediaCache()
	expired.entries[key] = mediaEntry{image: &waE2E.ImageMessage{}, received: time.Now().Add(-mediaMaxAge - time.Second)}
	expired.order = []string{key}
	assertKind(t, &sidecar{media: expired}, "Expired")

	failed := newMediaCache()
	failed.insert(key, &waE2E.ImageMessage{Mimetype: strptr("image/png")}, time.Now())
	assertKind(t, &sidecar{media: failed, downloadMedia: func(context.Context, *waE2E.ImageMessage) ([]byte, error) {
		return nil, errors.New("download failed")
	}}, "DownloadFailed")

	large := newMediaCache()
	large.insert(key, &waE2E.ImageMessage{Mimetype: strptr("image/png"), FileLength: uint64ptr(mediaMaxSize + 1)}, time.Now())
	assertKind(t, &sidecar{media: large}, "TooLarge")

	actualLarge := newMediaCache()
	actualLarge.insert(key, &waE2E.ImageMessage{Mimetype: strptr("image/png")}, time.Now())
	assertKind(t, &sidecar{media: actualLarge, downloadMedia: func(context.Context, *waE2E.ImageMessage) ([]byte, error) {
		return make([]byte, mediaMaxSize+1), nil
	}}, "TooLarge")

	unsupported := newMediaCache()
	unsupported.insert(key, &waE2E.ImageMessage{Mimetype: strptr("image/tiff")}, time.Now())
	assertKind(t, &sidecar{media: unsupported}, "DownloadFailed")
}

func TestDownloadMediaWritesPrivateFile(t *testing.T) {
	t.Setenv("AUGMENTAGENT_WA_MEDIA_DIR", t.TempDir())
	key := "15551234567@s.whatsapp.net|image-1"
	cache := newMediaCache()
	cache.insert(key, &waE2E.ImageMessage{Mimetype: strptr("image/png")}, time.Now())
	s := &sidecar{media: cache, downloadMedia: func(context.Context, *waE2E.ImageMessage) ([]byte, error) {
		return []byte("image bytes"), nil
	}}
	response := exchangeMedia(t, s, `{"version":1,"request_id":"media","op":"download_media","params":{"key":"`+key+`"}}`)
	if !response.OK {
		t.Fatalf("download failed: %+v", response)
	}
	result := response.Result.(map[string]interface{})
	path, _ := result["path"].(string)
	if result["mime"] != "image/png" {
		t.Fatalf("mime = %+v", result)
	}
	bytes, err := os.ReadFile(path)
	if err != nil || string(bytes) != "image bytes" {
		t.Fatalf("file = %q, %v", bytes, err)
	}
	info, err := os.Stat(path)
	if err != nil || info.Mode().Perm() != 0600 {
		t.Fatalf("file mode = %v, %v", info.Mode(), err)
	}
}
