package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"sync"
	"time"

	"go.mau.fi/whatsmeow/proto/waE2E"
)

const (
	mediaCacheLimit = 500
	mediaMaxAge     = 48 * time.Hour
	mediaMaxSize    = 8 * 1024 * 1024
)

type mediaState int

const (
	mediaAvailable mediaState = iota
	mediaMissing
	mediaExpired
)

type mediaEntry struct {
	image    *waE2E.ImageMessage
	received time.Time
}

type mediaCache struct {
	mu      sync.Mutex
	entries map[string]mediaEntry
	order   []string
}

func newMediaCache() *mediaCache {
	return &mediaCache{entries: make(map[string]mediaEntry)}
}

func (c *mediaCache) insert(key string, image *waE2E.ImageMessage, received time.Time) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if _, ok := c.entries[key]; ok {
		c.removeFromOrder(key)
	}
	c.entries[key] = mediaEntry{image: image, received: received}
	c.order = append(c.order, key)
	c.prune(time.Now())
	for len(c.order) > mediaCacheLimit {
		oldest := c.order[0]
		c.order = c.order[1:]
		delete(c.entries, oldest)
	}
}

func (c *mediaCache) get(key string, now time.Time) (*waE2E.ImageMessage, mediaState) {
	c.mu.Lock()
	defer c.mu.Unlock()
	entry, ok := c.entries[key]
	if !ok {
		return nil, mediaMissing
	}
	if now.Sub(entry.received) > mediaMaxAge {
		delete(c.entries, key)
		c.removeFromOrder(key)
		return nil, mediaExpired
	}
	return entry.image, mediaAvailable
}

func (c *mediaCache) len() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return len(c.entries)
}

func (c *mediaCache) prune(now time.Time) {
	for key, entry := range c.entries {
		if now.Sub(entry.received) > mediaMaxAge {
			delete(c.entries, key)
			c.removeFromOrder(key)
		}
	}
}

func (c *mediaCache) removeFromOrder(key string) {
	for i, candidate := range c.order {
		if candidate == key {
			c.order = append(c.order[:i], c.order[i+1:]...)
			return
		}
	}
}

func mediaDirectory() string {
	if dir := os.Getenv("AUGMENTAGENT_WA_MEDIA_DIR"); dir != "" {
		return dir
	}
	state := os.Getenv("XDG_STATE_HOME")
	if state == "" {
		home, _ := os.UserHomeDir()
		state = filepath.Join(home, ".local", "state")
	}
	return filepath.Join(state, "augmentagent", "wa-media")
}

func imageExtension(mime string) (string, bool) {
	switch mime {
	case "image/jpeg":
		return "jpg", true
	case "image/png":
		return "png", true
	case "image/webp":
		return "webp", true
	case "image/gif":
		return "gif", true
	default:
		return "", false
	}
}

func (s *sidecar) opDownloadMedia(conn net.Conn, req rpcRequest) {
	var params struct {
		Key string `json:"key"`
	}
	if err := json.Unmarshal(req.Params, &params); err != nil || params.Key == "" {
		s.fail(conn, req.RequestID, "NotCached", "media is not cached")
		return
	}
	if s.media == nil {
		s.fail(conn, req.RequestID, "NotCached", "media is not cached")
		return
	}
	image, state := s.media.get(params.Key, time.Now())
	switch state {
	case mediaMissing:
		s.fail(conn, req.RequestID, "NotCached", "media is not cached")
		return
	case mediaExpired:
		s.fail(conn, req.RequestID, "Expired", "cached media has expired")
		return
	}
	if image.GetFileLength() > mediaMaxSize {
		s.fail(conn, req.RequestID, "TooLarge", "media exceeds size limit")
		return
	}
	extension, ok := imageExtension(image.GetMimetype())
	if !ok {
		s.fail(conn, req.RequestID, "DownloadFailed", "unsupported media type")
		return
	}
	download := s.downloadMedia
	if download == nil {
		if s.client == nil {
			s.fail(conn, req.RequestID, "DownloadFailed", "media download unavailable")
			return
		}
		download = func(ctx context.Context, image *waE2E.ImageMessage) ([]byte, error) {
			return s.client.Download(ctx, image)
		}
	}
	bytes, err := download(context.Background(), image)
	if err != nil {
		s.fail(conn, req.RequestID, "DownloadFailed", "media download failed")
		return
	}
	if len(bytes) > mediaMaxSize {
		s.fail(conn, req.RequestID, "TooLarge", "media exceeds size limit")
		return
	}
	dir := mediaDirectory()
	if err := privateDirectory(dir); err != nil {
		s.fail(conn, req.RequestID, "DownloadFailed", "media storage failed")
		return
	}
	sum := sha256.Sum256([]byte(params.Key))
	path := filepath.Join(dir, hex.EncodeToString(sum[:])+"."+extension)
	if err := os.WriteFile(path, bytes, 0600); err != nil {
		s.fail(conn, req.RequestID, "DownloadFailed", "media storage failed")
		return
	}
	if err := os.Chmod(path, 0600); err != nil {
		s.fail(conn, req.RequestID, "DownloadFailed", "media storage failed")
		return
	}
	s.ok(conn, req.RequestID, map[string]string{"path": path, "mime": image.GetMimetype()})
}

func mediaKey(chat string, id string) string {
	return fmt.Sprintf("%s|%s", chat, id)
}
