package main

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waE2E"
	"go.mau.fi/whatsmeow/types"
)

func TestSendFileDeliveryKeyIsIdempotent(t *testing.T) {
	ledger, err := openOutboundLedger(filepath.Join(t.TempDir(), "outbound.db"))
	if err != nil { t.Fatal(err) }
	defer ledger.Close()
	first, fresh, err := ledger.reserveDelivery("account", "chat", "key", string([]byte("file bytes")), "first")
	if err != nil || !fresh { t.Fatalf("first reservation: %v, fresh=%v", err, fresh) }
	if err := ledger.confirmDelivery("account", "chat", "key", first.ID); err != nil { t.Fatal(err) }
	second, fresh, err := ledger.reserveDelivery("account", "chat", "key", string([]byte("file bytes")), "second")
	if err != nil || fresh || second.ID != first.ID || !second.Sent { t.Fatalf("duplicate reservation: %#v fresh=%v err=%v", second, fresh, err) }
}

func TestSendFileRefusesPathsOutsideOutgoingDir(t *testing.T) {
	outgoing := t.TempDir()
	t.Setenv("AUGMENTAGENT_WA_OUTGOING_DIR", outgoing)
	outside := filepath.Join(t.TempDir(), "outside")
	if err := os.WriteFile(outside, []byte("x"), 0600); err != nil { t.Fatal(err) }
	if _, err := outgoingFile(outside); err == nil { t.Fatal("outside file accepted") }
	target := filepath.Join(outgoing, "target")
	if err := os.WriteFile(target, []byte("x"), 0600); err != nil { t.Fatal(err) }
	link := filepath.Join(outgoing, "link")
	if err := os.Symlink(target, link); err != nil { t.Fatal(err) }
	if _, err := outgoingFile(link); err == nil { t.Fatal("symlink accepted") }
	if _, err := outgoingFile(filepath.Join(outgoing, "..", filepath.Base(outside))); err == nil { t.Fatal("traversal accepted") }
}

type fakeFileTransport struct {
	owner   string
	uploads int
	sent    []*waE2E.Message
	nextID  int
}

func (f *fakeFileTransport) account() (string, bool) { return f.owner, f.owner != "" }
func (f *fakeFileTransport) connected() bool          { return true }
func (f *fakeFileTransport) newMessageID() types.MessageID {
	f.nextID++
	return types.MessageID(fmt.Sprintf("MSG%d", f.nextID))
}
func (f *fakeFileTransport) upload(_ context.Context, data []byte, _ whatsmeow.MediaType) (uploadedMedia, error) {
	f.uploads++
	return uploadedMedia{URL: "https://media.invalid/x", DirectPath: "/x", FileLength: uint64(len(data))}, nil
}
func (f *fakeFileTransport) send(_ context.Context, _ types.JID, msg *waE2E.Message, id types.MessageID) (types.MessageID, error) {
	f.sent = append(f.sent, msg)
	return id, nil
}

func sendFileOp(t *testing.T, s *sidecar, params map[string]string) rpcResponse {
	t.Helper()
	raw, _ := json.Marshal(params)
	server, client := net.Pipe()
	defer server.Close()
	defer client.Close()
	s.registerConn(server)
	defer s.unregisterConn(server)
	go s.opSendFile(server, rpcRequest{RequestID: "send", Op: "send_file", Version: 1, Params: raw})
	client.SetReadDeadline(time.Now().Add(2 * time.Second))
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

func stageOutgoing(t *testing.T, dir, name string, data []byte) string {
	t.Helper()
	path := filepath.Join(dir, name)
	if err := os.WriteFile(path, data, 0600); err != nil {
		t.Fatal(err)
	}
	return path
}

func fileSidecar(t *testing.T) (*sidecar, *fakeFileTransport, string) {
	t.Helper()
	outgoing := filepath.Join(t.TempDir(), "wa-outgoing")
	t.Setenv("AUGMENTAGENT_WA_OUTGOING_DIR", outgoing)
	if err := privateDirectory(outgoing); err != nil {
		t.Fatal(err)
	}
	ledger, err := openOutboundLedger(filepath.Join(t.TempDir(), "outbound.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ledger.Close() })
	fake := &fakeFileTransport{owner: "12025550111@s.whatsapp.net"}
	return &sidecar{outbound: ledger, fileTransport: fake}, fake, outgoing
}

func TestSendFileOpDuplicateDeliveryKeyUploadsAndSendsOnce(t *testing.T) {
	s, fake, outgoing := fileSidecar(t)
	params := func(path string) map[string]string {
		return map[string]string{"chat_jid": "12025550122@s.whatsapp.net", "file_name": "report.pdf",
			"mime_type": "application/pdf", "caption": "report", "path": path,
			"delivery_key": "answer-1", "account": fake.owner}
	}
	first := sendFileOp(t, s, params(stageOutgoing(t, outgoing, "a.upload", []byte("pdf bytes"))))
	second := sendFileOp(t, s, params(stageOutgoing(t, outgoing, "b.upload", []byte("pdf bytes"))))
	if !first.OK || !second.OK {
		t.Fatalf("send_file failed: %+v %+v", first, second)
	}
	if fmt.Sprint(first.Result) != fmt.Sprint(second.Result) {
		t.Fatalf("duplicate key returned a different message: %v vs %v", first.Result, second.Result)
	}
	if fake.uploads != 1 || len(fake.sent) != 1 {
		t.Fatalf("uploads=%d sends=%d, want 1/1", fake.uploads, len(fake.sent))
	}
	for _, name := range []string{"a.upload", "b.upload"} {
		if _, err := os.Stat(filepath.Join(outgoing, name)); !os.IsNotExist(err) {
			t.Fatalf("%s retained after definite outcome: %v", name, err)
		}
	}
}

// stagedFileProbe is a connection that records, at the moment the response is
// written, whether the staged upload is still on disk.
type stagedFileProbe struct {
	net.Conn
	path   string
	staged bool
	frame  []byte
}

func (c *stagedFileProbe) SetWriteDeadline(time.Time) error { return nil }
func (c *stagedFileProbe) Close() error                     { return nil }
func (c *stagedFileProbe) Write(b []byte) (int, error) {
	_, err := os.Lstat(c.path)
	c.staged = !os.IsNotExist(err)
	c.frame = append(c.frame, b...)
	return len(b), nil
}

func TestSendFileOpSettlesStagedFileBeforeReplying(t *testing.T) {
	s, fake, outgoing := fileSidecar(t)
	const chat = "12025550122@s.whatsapp.net"
	if _, fresh, err := s.outbound.reserveDelivery(fake.owner, chat, "unconfirmed", "pdf bytes", "EARLIER"); err != nil || !fresh {
		t.Fatalf("seed reservation: fresh=%v err=%v", fresh, err)
	}
	// The cases share one ledger: "duplicate" repeats the key "fresh" confirmed.
	for _, tc := range []struct {
		name, key, account string
		ok, staged         bool
	}{
		{"fresh", "answer-1", fake.owner, true, false},
		{"duplicate", "answer-1", fake.owner, true, false},
		{"definite failure", "answer-2", "someone-else", false, false},
		{"uncertain", "unconfirmed", fake.owner, false, true},
	} {
		path := stageOutgoing(t, outgoing, "probe.upload", []byte("pdf bytes"))
		raw, _ := json.Marshal(map[string]string{"chat_jid": chat, "file_name": "report.pdf",
			"mime_type": "application/pdf", "path": path, "delivery_key": tc.key, "account": tc.account})
		probe := &stagedFileProbe{path: path}
		s.registerConn(probe)
		s.opSendFile(probe, rpcRequest{RequestID: "send", Op: "send_file", Version: 1, Params: raw})
		s.unregisterConn(probe)
		var response rpcResponse
		if err := json.Unmarshal(probe.frame, &response); err != nil {
			t.Fatalf("%s: %v", tc.name, err)
		}
		if response.OK != tc.ok {
			t.Errorf("%s: unexpected response: %+v", tc.name, response)
		}
		if probe.staged != tc.staged {
			t.Errorf("%s: staged file present when replying = %v, want %v", tc.name, probe.staged, tc.staged)
		}
	}
}

func TestSendFileOpBuildsImageAndDocumentWithQuotedContext(t *testing.T) {
	s, fake, outgoing := fileSidecar(t)
	for _, tc := range []struct{ name, mime string }{{"photo.jpg", "image/jpeg"}, {"report.pdf", "application/pdf"}} {
		response := sendFileOp(t, s, map[string]string{"chat_jid": "12025550122@s.whatsapp.net",
			"file_name": tc.name, "mime_type": tc.mime, "caption": "see " + tc.name,
			"path": stageOutgoing(t, outgoing, tc.name+".upload", []byte(tc.name)), "reply_to": "QUOTED"})
		if !response.OK {
			t.Fatalf("%s: %+v", tc.name, response)
		}
	}
	if len(fake.sent) != 2 {
		t.Fatalf("sends=%d", len(fake.sent))
	}
	image := fake.sent[0].GetImageMessage()
	if image == nil || image.GetCaption() != "see photo.jpg" || image.GetMimetype() != "image/jpeg" ||
		image.GetContextInfo().GetStanzaID() != "QUOTED" || fake.sent[0].GetDocumentMessage() != nil {
		t.Fatalf("image message wrong: %+v", fake.sent[0])
	}
	doc := fake.sent[1].GetDocumentMessage()
	if doc == nil || doc.GetFileName() != "report.pdf" || doc.GetCaption() != "see report.pdf" ||
		doc.GetContextInfo().GetStanzaID() != "QUOTED" || fake.sent[1].GetImageMessage() != nil {
		t.Fatalf("document message wrong: %+v", fake.sent[1])
	}
}

func TestTextMessageQuotesOnlyWhenReplyToIsSet(t *testing.T) {
	plain := textMessage("hello", "")
	if plain.GetConversation() != "hello" || plain.GetExtendedTextMessage() != nil {
		t.Fatalf("plain text changed shape: %+v", plain)
	}
	quoted := textMessage("hello", "QUOTED")
	if quoted.GetConversation() != "" || quoted.GetExtendedTextMessage().GetText() != "hello" ||
		quoted.GetExtendedTextMessage().GetContextInfo().GetStanzaID() != "QUOTED" {
		t.Fatalf("quoted text wrong: %+v", quoted)
	}
}
