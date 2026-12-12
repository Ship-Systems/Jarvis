package main

import (
	"os"
	"path/filepath"
	"testing"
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
