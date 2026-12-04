package broker

import "context"

// updateHandlers configures individual callbacks for fixtures using concurrent
// fake broker sessions. Production installs the complete set atomically.
func (s *Service) updateHandlers(update func(*Handlers)) {
	for {
		prior := s.handlers.Load()
		next := *s.inbound()
		update(&next)
		if s.handlers.CompareAndSwap(prior, &next) {
			return
		}
	}
}

func (s *Service) SetResultHandler(handler ResultHandler) {
	s.updateHandlers(func(handlers *Handlers) { handlers.Result = handler })
}

func (s *Service) SetEventHandler(handler EventHandler) {
	s.updateHandlers(func(handlers *Handlers) { handlers.Event = handler })
}

func (s *Service) SetQueryHandler(handler QueryHandler) {
	s.updateHandlers(func(handlers *Handlers) { handlers.Query = handler })
}

func (s *Service) SetSelfStatusHandler(handler SelfStatusHandler) {
	s.updateHandlers(func(handlers *Handlers) { handlers.SelfStatus = handler })
}

func (s *Service) SetReadyHandler(handler ReadyHandler) {
	s.updateHandlers(func(handlers *Handlers) { handlers.Ready = handler })
}

func (s *Service) SetReadyVerifier(handler ReadyHandler) {
	s.updateHandlers(func(handlers *Handlers) { handlers.VerifyReady = handler })
}

func (s *Service) SetHostKeyHandler(handler HostKeyHandler) {
	s.updateHandlers(func(handlers *Handlers) { handlers.RememberKey = handler })
}

func (s *Service) SetReadyHook(handler func(context.Context) error) {
	s.updateHandlers(func(handlers *Handlers) { handlers.Connected = handler })
}
