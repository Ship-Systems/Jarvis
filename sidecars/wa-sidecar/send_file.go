package main

import (
	"context"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strings"
	"time"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waE2E"
	"go.mau.fi/whatsmeow/types"
)

const maxOutgoingFileSize = 16 * 1024 * 1024

type uploadedMedia struct {
	URL, DirectPath string
	MediaKey, FileEncSHA256, FileSHA256 []byte
	FileLength uint64
}

type mediaUploader interface {
	Upload(context.Context, []byte, whatsmeow.MediaType) (uploadedMedia, error)
}

type whatsmeowUploader struct { client *whatsmeow.Client }

func (u whatsmeowUploader) Upload(ctx context.Context, data []byte, kind whatsmeow.MediaType) (uploadedMedia, error) {
	r, err := u.client.Upload(ctx, data, kind)
	if err != nil { return uploadedMedia{}, err }
	return uploadedMedia{URL: r.URL, DirectPath: r.DirectPath, MediaKey: r.MediaKey,
		FileEncSHA256: r.FileEncSHA256, FileSHA256: r.FileSHA256, FileLength: r.FileLength}, nil
}

func outgoingFile(path string) ([]byte, error) {
	dir, err := filepath.Abs(outgoingDir())
	if err != nil { return nil, err }
	if err := privateDirectory(dir); err != nil { return nil, err }
	clean, err := filepath.Abs(filepath.Clean(path))
	if err != nil || filepath.Dir(clean) != dir || filepath.Base(clean) == "." {
		return nil, fmt.Errorf("path must name a direct outgoing file")
	}
	info, err := os.Lstat(clean)
	if err != nil { return nil, err }
	if !info.Mode().IsRegular() || info.Mode()&os.ModeSymlink != 0 {
		return nil, fmt.Errorf("path is not a regular file")
	}
	if info.Size() > maxOutgoingFileSize { return nil, fmt.Errorf("file is too large") }
	return os.ReadFile(clean)
}

func (s *sidecar) opSendFile(conn net.Conn, req rpcRequest) {
	var p struct {
		ChatJID string `json:"chat_jid"`
		FileName string `json:"file_name"`
		MimeType string `json:"mime_type"`
		Caption string `json:"caption"`
		Path string `json:"path"`
		Key string `json:"delivery_key"`
		Account string `json:"account"`
		ReplyTo string `json:"reply_to"`
	}
	if err := json.Unmarshal(req.Params, &p); err != nil || p.ChatJID == "" || p.FileName == "" || p.MimeType == "" || p.Path == "" {
		s.fail(conn, req.RequestID, "BadRequest", "chat_jid, file_name, mime_type and path required"); return
	}
	data, err := outgoingFile(p.Path)
	if err != nil {
		s.fail(conn, req.RequestID, "BadRequest", "invalid outgoing file"); return
	}
	definite := true
	defer func() { if definite { _ = os.Remove(p.Path) } }()
	if s.client == nil || s.client.Store.ID == nil { s.fail(conn, req.RequestID, "NotPaired", "no linked device"); return }
	if p.Key != "" && (len(p.Key) > 256 || p.Account != s.client.Store.ID.ToNonAD().String()) {
		s.fail(conn, req.RequestID, "BadRequest", "invalid delivery identity"); return
	}
	if !s.client.IsConnected() { s.fail(conn, req.RequestID, "NotConnected", "websocket not connected"); return }
	jid, err := types.ParseJID(p.ChatJID)
	if err != nil { s.fail(conn, req.RequestID, "BadRequest", "bad jid"); return }
	if s.outbound == nil { s.fail(conn, req.RequestID, "Internal", "outbound identity store unavailable"); return }
	account, chat := s.client.Store.ID.ToNonAD().String(), jid.ToNonAD().String()
	messageID := s.client.GenerateMessageID()
	if p.Key != "" {
		rec, fresh, err := s.outbound.reserveDelivery(account, chat, p.Key, string(data), string(messageID))
		if err != nil { s.fail(conn, req.RequestID, "Internal", "delivery reservation failed"); return }
		if !fresh {
			if rec.Sent { s.ok(conn, req.RequestID, map[string]interface{}{"message_id": rec.ID}) } else { definite = false; s.fail(conn, req.RequestID, "Uncertain", "delivery outcome unknown") }
			return
		}
	} else if err := s.outbound.reserve(account, chat, string(messageID)); err != nil { s.fail(conn, req.RequestID, "Internal", "outbound identity reservation failed"); return }
	uploader := s.uploadMedia
	if uploader == nil { uploader = whatsmeowUploader{s.client} }
	kind := whatsmeow.MediaDocument
	if strings.HasPrefix(strings.ToLower(p.MimeType), "image/") { kind = whatsmeow.MediaImage }
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second); defer cancel()
	upload, err := uploader.Upload(ctx, data, kind)
	if err != nil { definite = false; s.fail(conn, req.RequestID, "SendFailed", err.Error()); return }
	contextInfo := (*waE2E.ContextInfo)(nil)
	if p.ReplyTo != "" { contextInfo = &waE2E.ContextInfo{StanzaID: &p.ReplyTo} }
	var msg *waE2E.Message
	if kind == whatsmeow.MediaImage {
		msg = &waE2E.Message{ImageMessage: &waE2E.ImageMessage{URL: &upload.URL, DirectPath: &upload.DirectPath, MediaKey: upload.MediaKey, FileEncSHA256: upload.FileEncSHA256, FileSHA256: upload.FileSHA256, FileLength: &upload.FileLength, Mimetype: &p.MimeType, Caption: &p.Caption, ContextInfo: contextInfo}}
	} else {
		msg = &waE2E.Message{DocumentMessage: &waE2E.DocumentMessage{URL: &upload.URL, DirectPath: &upload.DirectPath, MediaKey: upload.MediaKey, FileEncSHA256: upload.FileEncSHA256, FileSHA256: upload.FileSHA256, FileLength: &upload.FileLength, Mimetype: &p.MimeType, Caption: &p.Caption, FileName: &p.FileName, ContextInfo: contextInfo}}
	}
	resp, err := s.client.SendMessage(ctx, jid, msg, whatsmeow.SendRequestExtra{ID: messageID})
	if err != nil { definite = false; s.fail(conn, req.RequestID, "SendFailed", err.Error()); return }
	if p.Key != "" && (resp.ID != messageID || s.outbound.confirmDelivery(account, chat, p.Key, string(resp.ID)) != nil) {
		definite = false; s.fail(conn, req.RequestID, "Uncertain", "delivery confirmation unavailable"); return
	}
	s.ok(conn, req.RequestID, map[string]interface{}{"message_id": resp.ID})
}
