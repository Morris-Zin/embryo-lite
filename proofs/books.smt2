; The books balance, proved for amounts of any size. Run: z3 proofs/books.smt2
; Each part asks for a voucher that leaves the books out of balance. "unsat" means none does.
;
; A shop has goods, money and what customers and suppliers owe it, less what it owes suppliers
; and customers who paid ahead.
; That is always what it began with, what came from elsewhere, and what it earned. Each part
; below is one kind of voucher, and says what it adds to each of these. It is the rule that is
; proved here, not the program. That the program writes the same is tested after every voucher in
; tests/accounting.rs, and `embryo-lite check` adds it up for the real books.

(define-fun balances ((goods Int) (money Int) (customers Int) (suppliers_owe Int) (owed Int)
                      (elsewhere Int) (earned Int)) Bool
  (= (- (+ goods money customers suppliers_owe) owed) (+ elsewhere earned)))

; What can be any amount: of the voucher, paid now, set off, of transport, and two costs.
(declare-const total Int)
(declare-const paid Int)
(declare-const credit Int)
(declare-const freight Int)
(declare-const cost Int)
(declare-const real Int)
(assert (and (>= total 0) (>= paid 0) (>= credit 0) (<= (+ paid credit) total)))
(assert (and (>= freight 0) (>= cost 0) (>= real 0)))

(echo "a sale: goods leave at their cost, and the customer pays or owes the rest")
(push) (assert (not (balances (- cost) paid (- total paid) 0 0 0 (- total cost)))) (check-sat) (pop)

(echo "a later payment, and undoing it")
(push)
(assert (or (not (balances 0 paid (- paid) 0 0 0 0)) (not (balances 0 (- paid) paid 0 0 0 0))))
(check-sat)
(pop)

(echo "goods come back: they are worth their cost, clear debts, and the rest is paid back")
(push)
(assert (not (balances cost (- credit total) (- credit) 0 0 0 (- cost total))))
(check-sat)
(pop)

(echo "broken goods come back: their cost is lost. Found good later, it is not")
(push)
(assert (or (not (balances 0 (- credit total) (- credit) 0 0 0 (- total)))
            (not (balances cost 0 0 0 0 0 cost))))
(check-sat)
(pop)

(echo "a purchase: goods are worth their price and the transport, and nothing is earned")
(push)
(assert (not (balances (+ total freight) (- (+ paid freight)) 0 0 (- total paid) 0 0)))
(check-sat)
(pop)

(echo "goods that were sold first: the difference to what they were taken to cost is earned")
(push)
(assert (not (balances (+ (- total real) cost) (- total) 0 0 0 0 (- cost real))))
(check-sat)
(pop)

(echo "a purchase is undone, and what its goods cost in sales is corrected")
(push)
(assert (not (balances (+ (- (+ total freight)) real) (+ paid freight) 0 0 (- paid total) 0 real)))
(check-sat)
(pop)

(echo "goods go back to the supplier, for money, for less debt, or for what it then owes")
(push)
(assert (not (balances (- cost) paid 0 (- total paid credit) (- credit) 0 (- total cost))))
(check-sat)
(pop)

(echo "the supplier pays what it owes for goods that went back")
(push) (assert (not (balances 0 paid 0 (- paid) 0 0 0))) (check-sat) (pop)

; What was paid ahead is owed to the customer, so it stands on the side of what the shop owes.
(echo "a customer pays ahead, that pays a debt, and money paid ahead goes back")
(push)
(assert (or (not (balances 0 paid 0 0 paid 0 0)) (not (balances 0 0 (- paid) 0 (- paid) 0 0))
            (not (balances 0 (- paid) 0 0 (- paid) 0 0))))
(check-sat)
(pop)

(echo "paying a supplier, and an expense")
(push)
(assert (or (not (balances 0 (- paid) 0 0 (- paid) 0 0)) (not (balances 0 (- paid) 0 0 0 0 (- paid)))))
(check-sat)
(pop)

(echo "goods or cash move to another shop, and both shops together have what they had")
(push)
(assert (or (not (balances (- cost) (- paid) 0 0 0 (- (+ cost paid)) 0))
            (not (balances cost paid 0 0 0 (+ cost paid) 0))
            (not (= 0 (+ (- (+ cost paid)) (+ cost paid))))))
(check-sat)
(pop)

(echo "one shop takes money for the sale of another")
(push)
(assert (or (not (balances 0 paid 0 0 0 paid 0)) (not (balances 0 0 (- paid) 0 0 (- paid) 0))))
(check-sat)
(pop)

(echo "goods are lost, or more are found")
(push)
(assert (or (not (balances (- cost) 0 0 0 0 0 (- cost))) (not (balances cost 0 0 0 0 0 cost))))
(check-sat)
(pop)

(echo "goods and debts from before: nobody earned them")
(push) (assert (not (balances cost 0 total 0 credit (- (+ cost total) credit) 0))) (check-sat) (pop)

; Whatever a voucher adds, undoing it takes off again.
(declare-const a Int)
(declare-const b Int)
(declare-const c Int)
(declare-const d Int)
(declare-const e Int)
(declare-const f Int)
(declare-const g Int)
(echo "undoing a voucher that balances, of any kind")
(push)
(assert (and (balances a b c d e f g) (not (balances (- a) (- b) (- c) (- d) (- e) (- f) (- g)))))
(check-sat)
(pop)

; If every voucher balances, so do the books after any number of them: they began at nothing, and
; what balances before a voucher balances after it.
(declare-const has Int)
(declare-const came Int)
(declare-const more Int)
(declare-const came_too Int)
(echo "what balanced before a voucher that balances, balances after it")
(push)
(assert (and (= has came) (= more came_too) (not (= (+ has more) (+ came came_too)))))
(check-sat)
(pop)
