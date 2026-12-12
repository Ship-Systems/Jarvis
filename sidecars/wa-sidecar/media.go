package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"sync"
	"time"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waE2E"
)

const (
	mediaCacheLimit = 256
	mediaMaxAge     = 24 * time.Hour
)

const unavailableMediaMessage = "media is no longer available; ask the sender to resend"

type mediaState int

const (
	mediaAvailable mediaState = iota
	mediaMissing
	mediaExpired
)

type mediaEntry struct {
	part     whatsmeow.DownloadableMessage
	mimeType string
	fileName string
	size     uint64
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

func (c *mediaCache) insert(key string, entry mediaEntry, received time.Time) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if _, ok := c.entries[key]; ok {
		c.removeFromOrder(key)
	}
	entry.received = received
	c.entries[key] = entry
	c.order = append(c.order, key)
	c.prune(time.Now())
	for len(c.order) > mediaCacheLimit {
		oldest := c.order[0]
		c.order = c.order[1:]
		delete(c.entries, oldest)
	}
}

func (c *mediaCache) get(key string, now time.Time) (mediaEntry, mediaState) {
	c.mu.Lock()
	defer c.mu.Unlock()
	entry, ok := c.entries[key]
	if !ok {
		return mediaEntry{}, mediaMissing
	}
	if now.Sub(entry.received) > mediaMaxAge {
		delete(c.entries, key)
		c.removeFromOrder(key)
		return mediaEntry{}, mediaExpired
	}
	return entry, mediaAvailable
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

func retainedMedia(m *waE2E.Message) (mediaEntry, bool) {
	if m == nil {
		return mediaEntry{}, false
	}
	if v := m.GetImageMessage(); v != nil {
		return mediaEntry{part: v, mimeType: v.GetMimetype(), size: v.GetFileLength()}, true
	}
	if v := m.GetDocumentMessage(); v != nil {
		return mediaEntry{part: v, mimeType: v.GetMimetype(), fileName: v.GetFileName(), size: v.GetFileLength()}, true
	}
	if v := m.GetVideoMessage(); v != nil {
		return mediaEntry{part: v, mimeType: v.GetMimetype(), size: v.GetFileLength()}, true
	}
	if v := m.GetAudioMessage(); v != nil {
		return mediaEntry{part: v, mimeType: v.GetMimetype(), size: v.GetFileLength()}, true
	}
	if v := m.GetStickerMessage(); v != nil {
		return mediaEntry{part: v, mimeType: v.GetMimetype(), size: v.GetFileLength()}, true
	}
	return mediaEntry{}, false
}

func mediaDirectory() string {
	return filepath.Join(filepath.Dir(storePath()), "media")
}

func mediaExtension(mime string) string {
	switch mime {
	case "image/jpeg":
		return "jpg"
	case "image/png":
		return "png"
	case "image/webp":
		return "webp"
	case "image/gif":
		return "gif"
	case "video/mp4":
		return "mp4"
	case "audio/ogg":
		return "ogg"
	case "audio/mpeg":
		return "mp3"
	case "application/pdf":
		return "pdf"
	default:
		return "bin"
	}
}

func (s *sidecar) opDownloadMedia(conn net.Conn, req rpcRequest) {
	var params struct {
		ChatJID   string `json:"chat_jid"`
		MessageID string `json:"message_id"`
		MaxBytes  int64 `json:"max_bytes"`
	}
	if err := json.Unmarshal(req.Params, &params); err != nil || params.ChatJID == "" || params.MessageID == "" || params.MaxBytes <= 0 {
		s.fail(conn, req.RequestID, "BadRequest", "chat_jid, message_id, and positive max_bytes required")
		return
	}
	chat, err := validChatJID(params.ChatJID)
	if err != nil {
		s.fail(conn, req.RequestID, "BadRequest", "bad jid")
		return
	}
	if s.media == nil {
		s.fail(conn, req.RequestID, "Unavailable", unavailableMediaMessage)
		return
	}
	entry, state := s.media.get(mediaKey(chat, params.MessageID), time.Now())
	if state != mediaAvailable {
		s.fail(conn, req.RequestID, "Unavailable", unavailableMediaMessage)
		return
	}
	if entry.size > uint64(params.MaxBytes) {
		s.fail(conn, req.RequestID, "TooLarge", "media exceeds size limit")
		return
	}
	download := s.downloadMedia
	if download == nil {
		if s.client == nil {
			s.fail(conn, req.RequestID, "DownloadFailed", "media download unavailable")
			return
		}
		download = s.client.Download
	}
	bytes, err := download(context.Background(), entry.part)
	if err != nil {
		s.fail(conn, req.RequestID, "DownloadFailed", "media download failed")
		return
	}
	if int64(len(bytes)) > params.MaxBytes {
		s.fail(conn, req.RequestID, "TooLarge", "media exceeds size limit")
		return
	}
	dir := mediaDirectory()
	if err := privateDirectory(dir); err != nil {
		s.fail(conn, req.RequestID, "DownloadFailed", "media storage failed")
		return
	}
	sum := sha256.Sum256(bytes)
	hash := hex.EncodeToString(sum[:])
	path := filepath.Join(dir, hash+"."+mediaExtension(entry.mimeType))
	if err := os.WriteFile(path, bytes, 0600); err != nil {
		s.fail(conn, req.RequestID, "DownloadFailed", "media storage failed")
		return
	}
	if err := os.Chmod(path, 0600); err != nil {
		s.fail(conn, req.RequestID, "DownloadFailed", "media storage failed")
		return
	}
	s.ok(conn, req.RequestID, map[string]interface{}{
		"path": path, "size": len(bytes), "sha256": hash,
		"mime_type": entry.mimeType, "file_name": entry.fileName,
	})
}

func mediaKey(chat string, id string) string {
	return chat + "|" + id
}
