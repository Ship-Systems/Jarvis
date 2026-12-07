package main

import (
	"path/filepath"
	"testing"
)

func testHistory(t *testing.T) *historyLedger {
	t.Helper()
	l, err := openHistoryLedger(filepath.Join(t.TempDir(), "history.db"))
	if err != nil { t.Fatal(err) }
	t.Cleanup(func() { _ = l.Close() })
	return l
}
func record(t *testing.T, l *historyLedger, account, chat, id string, timestamp int64) {
	t.Helper()
	if err := l.store(historyMessage{Account: account, Chat: chat, ID: id, Sender: "sender@s.whatsapp.net", PushName: "Example", Text: id, Timestamp: timestamp}); err != nil { t.Fatal(err) }
}
func TestHistoryPagesStoredMessagesWithCursor(t *testing.T) {
	l := testHistory(t)
	for i, id := range []string{"a", "b", "c", "d", "e"} { record(t,l,"account@s.whatsapp.net","chat@s.whatsapp.net",id,int64(i+1)) }
	before := ""
	var got []string
	for _, want := range []int{2,2,1} {
		page, next, _, exists, err := l.page("account@s.whatsapp.net","chat@s.whatsapp.net",2,before)
		if err != nil || !exists || len(page) != want { t.Fatalf("page: %d %v %v",len(page),exists,err) }
		for _, message := range page { got=append(got,message["id"].(string)) }
		before = next
	}
	if before != "" { t.Fatalf("last page cursor = %q", before) }
	if want := []string{"e","d","c","b","a"}; len(got)!=len(want) { t.Fatalf("messages = %v",got) } else { for i:=range want { if got[i]!=want[i] { t.Fatalf("messages = %v",got) } } }
}
func TestListChatsIncludesGroupsWithLastMessageTime(t *testing.T) {
	l:=testHistory(t)
	record(t,l,"account@s.whatsapp.net","one@s.whatsapp.net","one",10)
	record(t,l,"account@s.whatsapp.net","group@g.us","two",20)
	chats,err:=l.chats("account@s.whatsapp.net",50)
	if err != nil || len(chats)!=2 { t.Fatalf("chats: %v %v",chats,err) }
	if chats[0]["jid"]!="group@g.us" || chats[0]["last_message_at"]!=int64(20) || chats[0]["is_group"]!=true { t.Fatalf("group summary: %#v",chats[0]) }
}
func TestHistoryForUnseenChatIsUnavailable(t *testing.T) {
	l:=testHistory(t)
	_,_,_,exists,err:=l.page("account@s.whatsapp.net","unseen@s.whatsapp.net",50,"")
	if err != nil || exists { t.Fatalf("unseen chat: exists=%v err=%v",exists,err) }
}
func TestHistoryRedeliveryIsStoredOnce(t *testing.T) {
	l:=testHistory(t)
	record(t,l,"account@s.whatsapp.net","chat@s.whatsapp.net","same",1)
	record(t,l,"account@s.whatsapp.net","chat@s.whatsapp.net","same",1)
	page,_,_,_,err:=l.page("account@s.whatsapp.net","chat@s.whatsapp.net",50,"")
	if err != nil || len(page)!=1 { t.Fatalf("redelivery rows: %d %v",len(page),err) }
}
