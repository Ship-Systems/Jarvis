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

// fileSendTransport is the slice of the WhatsApp client that send_file needs.
// Production wraps whatsmeow; tests inject a fake to prove the op's
// reservation, upload and message construction without a network.
type fileSendTransport interface {
	account() (string, bool)
	connected() bool
	newMessageID() types.MessageID
	upload(context.Context, []byte, whatsmeow.MediaType) (uploadedMedia, error)
	send(context.Context, types.JID, *waE2E.Message, types.MessageID) (types.MessageID, error)
}

type whatsmeowFileTransport struct{ client *whatsmeow.Client }

func (t whatsmeowFileTransport) account() (string, bool) {
	if t.client == nil || t.client.Store == nil || t.client.Store.ID == nil {
		return "", false
	}
	return t.client.Store.ID.ToNonAD().String(), true
}

func (t whatsmeowFileTransport) connected() bool { return t.client.IsConnected() }

func (t whatsmeowFileTransport) newMessageID() types.MessageID { return t.client.GenerateMessageID() }

func (t whatsmeowFileTransport) upload(ctx context.Context, data []byte, kind whatsmeow.MediaType) (uploadedMedia, error) {
	r, err := t.client.Upload(ctx, data, kind)
	if err != nil {
		return uploadedMedia{}, err
	}
	return uploadedMedia{URL: r.URL, DirectPath: r.DirectPath, MediaKey: r.MediaKey,
		FileEncSHA256: r.FileEncSHA256, FileSHA256: r.FileSHA256, FileLength: r.FileLength}, nil
}

func (t whatsmeowFileTransport) send(ctx context.Context, jid types.JID, msg *waE2E.Message, id types.MessageID) (types.MessageID, error) {
	resp, err := t.client.SendMessage(ctx, jid, msg, whatsmeow.SendRequestExtra{ID: id})
	return resp.ID, err
}

func (s *sidecar) fileSender() fileSendTransport {
	if s.fileTransport != nil {
		return s.fileTransport
	}
	return whatsmeowFileTransport{s.client}
}

// textMessage builds a text send, quoting replyTo when one is given.
func textMessage(text, replyTo string) *waE2E.Message {
	if replyTo == "" {
		return &waE2E.Message{Conversation: &text}
	}
	return &waE2E.Message{ExtendedTextMessage: &waE2E.ExtendedTextMessage{Text: &text, ContextInfo: &waE2E.ContextInfo{StanzaID: &replyTo}}}
}

// fileMessage builds an image for image/* and a document for everything else.
func fileMessage(kind whatsmeow.MediaType, upload uploadedMedia, mimeType, caption, fileName, replyTo string) *waE2E.Message {
	var contextInfo *waE2E.ContextInfo
	if replyTo != "" {
		contextInfo = &waE2E.ContextInfo{StanzaID: &replyTo}
	}
	if kind == whatsmeow.MediaImage {
		return &waE2E.Message{ImageMessage: &waE2E.ImageMessage{URL: &upload.URL, DirectPath: &upload.DirectPath, MediaKey: upload.MediaKey, FileEncSHA256: upload.FileEncSHA256, FileSHA256: upload.FileSHA256, FileLength: &upload.FileLength, Mimetype: &mimeType, Caption: &caption, ContextInfo: contextInfo}}
	}
	return &waE2E.Message{DocumentMessage: &waE2E.DocumentMessage{URL: &upload.URL, DirectPath: &upload.DirectPath, MediaKey: upload.MediaKey, FileEncSHA256: upload.FileEncSHA256, FileSHA256: upload.FileSHA256, FileLength: &upload.FileLength, Mimetype: &mimeType, Caption: &caption, FileName: &fileName, ContextInfo: contextInfo}}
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
	// A definite outcome removes the staged file before replying, so a caller that
	// has its answer never finds the file. Outcomes that may still have been
	// delivered reply through s.fail directly and keep it.
	succeed := func(result interface{}) { _ = os.Remove(p.Path); s.ok(conn, req.RequestID, result) }
	reject := func(kind, msg string) { _ = os.Remove(p.Path); s.fail(conn, req.RequestID, kind, msg) }
	transport := s.fileSender()
	account, paired := transport.account()
	if !paired { reject("NotPaired", "no linked device"); return }
	if p.Key != "" && (len(p.Key) > 256 || p.Account != account) {
		reject("BadRequest", "invalid delivery identity"); return
	}
	if !transport.connected() { reject("NotConnected", "websocket not connected"); return }
	jid, err := types.ParseJID(p.ChatJID)
	if err != nil { reject("BadRequest", "bad jid"); return }
	if s.outbound == nil { reject("Internal", "outbound identity store unavailable"); return }
	chat := jid.ToNonAD().String()
	messageID := transport.newMessageID()
	if p.Key != "" {
		rec, fresh, err := s.outbound.reserveDelivery(account, chat, p.Key, string(data), string(messageID))
		if err != nil { reject("Internal", "delivery reservation failed"); return }
		if !fresh {
			if rec.Sent { succeed(map[string]interface{}{"message_id": rec.ID}) } else { s.fail(conn, req.RequestID, "Uncertain", "delivery outcome unknown") }
			return
		}
	} else if err := s.outbound.reserve(account, chat, string(messageID)); err != nil { reject("Internal", "outbound identity reservation failed"); return }
	kind := whatsmeow.MediaDocument
	if strings.HasPrefix(strings.ToLower(p.MimeType), "image/") { kind = whatsmeow.MediaImage }
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second); defer cancel()
	upload, err := transport.upload(ctx, data, kind)
	if err != nil { s.fail(conn, req.RequestID, "SendFailed", err.Error()); return }
	msg := fileMessage(kind, upload, p.MimeType, p.Caption, p.FileName, p.ReplyTo)
	sentID, err := transport.send(ctx, jid, msg, messageID)
	if err != nil { s.fail(conn, req.RequestID, "SendFailed", err.Error()); return }
	if p.Key != "" && (sentID != messageID || s.outbound.confirmDelivery(account, chat, p.Key, string(sentID)) != nil) {
		s.fail(conn, req.RequestID, "Uncertain", "delivery confirmation unavailable"); return
	}
	succeed(map[string]interface{}{"message_id": sentID})
}
