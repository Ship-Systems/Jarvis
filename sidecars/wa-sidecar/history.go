package main

import (
	"database/sql"
	"fmt"
	"strconv"
	"strings"
	"time"

	"go.mau.fi/whatsmeow/types"
)

type historyMessage struct {
	Account, ID, Chat, Sender, PushName, Text, QuotedID string
	Timestamp int64
	FromMe, IsEdit, IsRevoke bool
	Media interface{}
}

type historyLedger struct { db *sql.DB }

func openHistoryLedger(path string) (*historyLedger, error) {
	db, err := sql.Open("sqlite", path)
	if err != nil { return nil, err }
	db.SetMaxOpenConns(1)
	_, err = db.Exec(`PRAGMA busy_timeout=5000;
CREATE TABLE IF NOT EXISTS wa_messages (
 account TEXT NOT NULL, chat TEXT NOT NULL, id TEXT NOT NULL, sender TEXT NOT NULL,
 push_name TEXT NOT NULL, text TEXT NOT NULL, timestamp INTEGER NOT NULL,
 from_me INTEGER NOT NULL, quoted_id TEXT NOT NULL, media_kind TEXT NOT NULL,
 is_edit INTEGER NOT NULL, is_revoke INTEGER NOT NULL, known_since INTEGER NOT NULL,
 PRIMARY KEY(account, chat, id));
CREATE INDEX IF NOT EXISTS wa_messages_history ON wa_messages(account, chat, timestamp DESC, id DESC);`)
	if err != nil { db.Close(); return nil, err }
	return &historyLedger{db: db}, nil
}
func (l *historyLedger) Close() error { return l.db.Close() }

func (l *historyLedger) store(m historyMessage) error {
	if m.Account == "" || m.Chat == "" || m.ID == "" { return fmt.Errorf("message identity unavailable") }
	kind := ""
	if media, ok := m.Media.(map[string]interface{}); ok { kind, _ = media["kind"].(string) }
	_, err := l.db.Exec(`INSERT INTO wa_messages(account,chat,id,sender,push_name,text,timestamp,from_me,quoted_id,media_kind,is_edit,is_revoke,known_since)
VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)
ON CONFLICT(account,chat,id) DO UPDATE SET sender=excluded.sender,push_name=excluded.push_name,text=excluded.text,timestamp=excluded.timestamp,from_me=excluded.from_me,quoted_id=excluded.quoted_id,media_kind=excluded.media_kind,is_edit=excluded.is_edit,is_revoke=excluded.is_revoke`,
		m.Account,m.Chat,m.ID,m.Sender,m.PushName,m.Text,m.Timestamp,m.FromMe,m.QuotedID,kind,m.IsEdit,m.IsRevoke,time.Now().Unix())
	return err
}

func historyCursor(timestamp int64, id string) string { return strconv.FormatInt(timestamp, 10)+":"+id }
func parseHistoryCursor(cursor string) (int64, string, error) {
	parts := strings.SplitN(cursor, ":", 2)
	if len(parts) != 2 || parts[1] == "" { return 0, "", fmt.Errorf("invalid cursor") }
	ts, err := strconv.ParseInt(parts[0], 10, 64)
	if err != nil { return 0, "", fmt.Errorf("invalid cursor") }
	return ts, parts[1], nil
}
func validChatJID(raw string) (string, error) {
	jid, err := types.ParseJID(raw)
	if err != nil || jid.User == "" || jid.Server == "" { return "", fmt.Errorf("bad jid") }
	return jid.ToNonAD().String(), nil
}
func historyLimit(limit int) int { if limit <= 0 { return 50 }; if limit > 200 { return 200 }; return limit }

func (l *historyLedger) page(account, chat string, limit int, before string) ([]map[string]interface{}, string, int64, bool, error) {
	var known sql.NullInt64
	err := l.db.QueryRow("SELECT MIN(known_since) FROM wa_messages WHERE account=? AND chat=?", account, chat).Scan(&known)
	if err != nil { return nil, "", 0, false, err }
	if !known.Valid { return nil, "", 0, false, nil }
	args := []interface{}{account, chat}
	where := ""
	if before != "" {
		ts, id, err := parseHistoryCursor(before); if err != nil { return nil, "", 0, false, err }
		where = " AND (timestamp < ? OR (timestamp = ? AND id < ?))"
		args = append(args, ts, ts, id)
	}
	args = append(args, limit+1)
	rows, err := l.db.Query("SELECT id,chat,sender,push_name,text,timestamp,from_me,quoted_id,media_kind,is_edit,is_revoke FROM wa_messages WHERE account=? AND chat=?"+where+" ORDER BY timestamp DESC,id DESC LIMIT ?", args...)
	if err != nil { return nil, "", 0, false, err }
	defer rows.Close()
	result := []map[string]interface{}{}
	for rows.Next() {
		var id, rowChat, sender, push, text, quoted, media string; var ts int64; var from, edit, revoke bool
		if err := rows.Scan(&id,&rowChat,&sender,&push,&text,&ts,&from,&quoted,&media,&edit,&revoke); err != nil { return nil,"",0,false,err }
		m := map[string]interface{}{"id":id,"chat":rowChat,"sender":sender,"push_name":push,"text":text,"timestamp":ts,"from_me":from,"quoted_message_id":quoted,"is_edit":edit,"is_revoke":revoke}
		if media != "" { m["media"] = map[string]interface{}{"kind":media} }
		result = append(result,m)
	}
	if err := rows.Err(); err != nil { return nil,"",0,false,err }
	next := ""
	if len(result) > limit { result = result[:limit]; last := result[len(result)-1]; next = historyCursor(last["timestamp"].(int64), last["id"].(string)) }
	return result,next,known.Int64,true,nil
}

func (l *historyLedger) chats(account string, limit int) ([]map[string]interface{}, error) {
	rows, err := l.db.Query(`SELECT chat, MAX(timestamp), (SELECT push_name FROM wa_messages x WHERE x.account=m.account AND x.chat=m.chat ORDER BY timestamp DESC,id DESC LIMIT 1) FROM wa_messages m WHERE account=? GROUP BY chat ORDER BY MAX(timestamp) DESC,chat DESC LIMIT ?`, account, limit)
	if err != nil { return nil,err }; defer rows.Close()
	result:=[]map[string]interface{}{}
	for rows.Next() { var chat,name string; var timestamp int64; if err:=rows.Scan(&chat,&timestamp,&name);err!=nil{return nil,err}; result=append(result,map[string]interface{}{"jid":chat,"name":name,"last_message_at":timestamp,"is_group":strings.HasSuffix(chat,"@g.us")}) }
	return result,rows.Err()
}
