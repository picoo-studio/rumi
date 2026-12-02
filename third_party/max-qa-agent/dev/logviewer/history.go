package logviewer

import (
	"context"
	"errors"
	"fmt"
	"path/filepath"
	"strings"
	"unicode/utf8"
)

var ErrInvalidQuery = errors.New("invalid query")

type HistoryQuery struct {
	Offset int
	Limit  int
	State  string
	Role   string
	Search string
}

type HistoryEntry struct {
	ID        int64    `json:"id"`
	Timestamp int64    `json:"timestamp"`
	Role      string   `json:"role"`
	Removed   bool     `json:"removed"`
	Raw       string   `json:"raw"`
	Message   *Message `json:"message"`
	Error     string   `json:"error,omitempty"`
}

type HistoryPage struct {
	Entries []HistoryEntry `json:"entries"`
	Total   int            `json:"total"`
	Offset  int            `json:"offset"`
	Limit   int            `json:"limit"`
}

func (s *Store) History(ctx context.Context, sessionID string, query HistoryQuery) (*HistoryPage, error) {
	if query.Offset < 0 || query.Limit < 1 || query.Limit > 200 {
		return nil, fmt.Errorf("%w: offset must be nonnegative and limit must be between 1 and 200", ErrInvalidQuery)
	}
	if query.State != "all" && query.State != "active" && query.State != "removed" {
		return nil, fmt.Errorf("%w: state must be all, active or removed", ErrInvalidQuery)
	}
	switch query.Role {
	case "", "all", "developer", "system", "user", "assistant", "tool", "other":
	default:
		return nil, fmt.Errorf("%w: role must be all, developer, system, user, assistant, tool or other", ErrInvalidQuery)
	}
	session, err := s.findSession(ctx, sessionID)
	if err != nil {
		return nil, err
	}
	path := filepath.Join(session.Path, "context.db")
	exists, err := fileExists(path)
	if err != nil {
		return nil, err
	}
	if !exists {
		return nil, fmt.Errorf("%w: context.db is not available", ErrNotFound)
	}
	db, err := openReadOnly(session.Path, path)
	if err != nil {
		return nil, err
	}
	defer db.Close()
	tx, err := db.BeginTx(ctx, nil)
	if err != nil {
		return nil, fmt.Errorf("begin history read: %w", err)
	}
	defer tx.Rollback()
	where := " WHERE 1 = 1"
	args := []any{}
	if query.State == "active" {
		where += " AND removed = 0"
	} else if query.State == "removed" {
		where += " AND removed != 0"
	}
	if query.Role == "other" {
		where += " AND role NOT IN ('developer', 'system', 'user', 'assistant', 'tool')"
	} else if query.Role != "" && query.Role != "all" {
		where += " AND role = ?"
		args = append(args, query.Role)
	}
	page := &HistoryPage{Entries: []HistoryEntry{}, Offset: query.Offset, Limit: query.Limit}
	words := strings.Fields(strings.ToLower(query.Search))
	statement := "SELECT id, timestamp, role, removed, message FROM history" + where + " ORDER BY id DESC, rowid DESC"
	if len(words) == 0 {
		if err := tx.QueryRowContext(ctx, "SELECT COUNT(*) FROM history"+where, args...).Scan(&page.Total); err != nil {
			return nil, fmt.Errorf("count history: %w", err)
		}
		statement += " LIMIT ? OFFSET ?"
		args = append(args, query.Limit, query.Offset)
	}
	rows, err := tx.QueryContext(ctx, statement, args...)
	if err != nil {
		return nil, fmt.Errorf("query history: %w", err)
	}
	for rows.Next() {
		var entry HistoryEntry
		if err := rows.Scan(&entry.ID, &entry.Timestamp, &entry.Role, &entry.Removed, &entry.Raw); err != nil {
			rows.Close()
			return nil, fmt.Errorf("read history: %w", err)
		}
		if len(words) > 0 {
			if !fuzzyMatches(fmt.Sprintf("%d %s %s", entry.ID, entry.Role, entry.Raw), words) {
				continue
			}
			position := page.Total
			page.Total++
			if position < query.Offset || len(page.Entries) >= query.Limit {
				continue
			}
		}
		page.Entries = append(page.Entries, entry)
	}
	err = rows.Err()
	rows.Close()
	if err != nil {
		return nil, fmt.Errorf("read history: %w", err)
	}
	if err := tx.Commit(); err != nil {
		return nil, fmt.Errorf("finish history read: %w", err)
	}
	for index := range page.Entries {
		entry := &page.Entries[index]
		message, err := parseMessage([]byte(entry.Raw), index+1)
		if err != nil {
			entry.Error = err.Error()
		} else {
			message.Status = "retained"
			if entry.Removed {
				message.Status = "removed"
			}
			entry.Message = &message
		}
	}
	return page, nil
}

func fuzzyMatches(value string, words []string) bool {
	text := strings.ToLower(value)
	for _, word := range words {
		offset := 0
		for _, character := range word {
			index := strings.IndexRune(text[offset:], character)
			if index < 0 {
				return false
			}
			offset += index + utf8.RuneLen(character)
		}
	}
	return true
}
