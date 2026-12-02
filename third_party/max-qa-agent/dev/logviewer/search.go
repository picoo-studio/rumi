package logviewer

import (
	"context"
	"fmt"
	"strings"
)

func (s *Store) SearchRounds(ctx context.Context, sessionID, query string) ([]int64, error) {
	overview, err := s.Overview(ctx, sessionID)
	if err != nil {
		return nil, err
	}
	words := strings.Fields(strings.ToLower(query))
	ids := make([]int64, 0)
	for _, round := range overview.Rounds {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if fuzzyMatches(overview.searchText[round.ID], words) {
			ids = append(ids, round.ID)
		}
	}
	return ids, nil
}

func roundSearchText(round *parsedRound) string {
	var text strings.Builder
	fmt.Fprintf(&text, "%d %s %s %s\n", round.summary.ID, round.summary.Timestamp, round.summary.Model, round.summary.Error)
	text.WriteString(round.request)
	text.WriteByte('\n')
	text.WriteString(round.response)
	for _, messages := range [][]Message{round.messages, round.responses} {
		for _, message := range messages {
			text.WriteByte('\n')
			text.WriteString(message.Content)
			for _, call := range message.ToolCalls {
				text.WriteByte('\n')
				text.WriteString(call.Arguments)
			}
		}
	}
	return strings.ToLower(text.String())
}
