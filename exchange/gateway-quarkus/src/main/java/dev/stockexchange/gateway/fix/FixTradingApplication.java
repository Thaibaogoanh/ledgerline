package dev.stockexchange.gateway.fix;

import dev.stockexchange.contracts.CancelOrderCommand;
import dev.stockexchange.contracts.NewOrderCommand;
import dev.stockexchange.contracts.OrderResult;
import dev.stockexchange.contracts.Side;
import dev.stockexchange.contracts.TradingPort;
import jakarta.enterprise.context.ApplicationScoped;
import quickfix.Application;
import quickfix.DoNotSend;
import quickfix.FieldNotFound;
import quickfix.IncorrectDataFormat;
import quickfix.IncorrectTagValue;
import quickfix.Message;
import quickfix.RejectLogon;
import quickfix.Session;
import quickfix.SessionID;
import quickfix.SessionNotFound;
import quickfix.UnsupportedMessageType;
import quickfix.field.Account;
import quickfix.field.AvgPx;
import quickfix.field.ClOrdID;
import quickfix.field.CumQty;
import quickfix.field.ExecID;
import quickfix.field.ExecType;
import quickfix.field.LeavesQty;
import quickfix.field.MsgType;
import quickfix.field.OrdStatus;
import quickfix.field.OrderID;
import quickfix.field.OrderQty;
import quickfix.field.OrigClOrdID;
import quickfix.field.Price;
import quickfix.field.Symbol;

import java.math.BigDecimal;
import java.util.concurrent.atomic.AtomicLong;

/**
 * QuickFIX/J application adapter. Session lifecycle is configured by an external
 * QuickFIX/J acceptor; this class owns only protocol-to-domain translation.
 */
@ApplicationScoped
public class FixTradingApplication implements Application {
    private static final int PRICE_SCALE = 4;

    private final TradingPort tradingPort;
    private final AtomicLong commandIds = new AtomicLong();

    public FixTradingApplication(TradingPort tradingPort) {
        this.tradingPort = tradingPort;
    }

    @Override
    public void onCreate(SessionID sessionId) {
    }

    @Override
    public void onLogon(SessionID sessionId) {
    }

    @Override
    public void onLogout(SessionID sessionId) {
    }

    @Override
    public void toAdmin(Message message, SessionID sessionId) {
    }

    @Override
    public void fromAdmin(Message message, SessionID sessionId)
            throws FieldNotFound, IncorrectDataFormat, IncorrectTagValue, RejectLogon {
    }

    @Override
    public void toApp(Message message, SessionID sessionId) throws DoNotSend {
    }

    @Override
    public void fromApp(Message message, SessionID sessionId)
            throws FieldNotFound, IncorrectDataFormat,
            IncorrectTagValue, UnsupportedMessageType {
        String messageType = message.getHeader().getString(MsgType.FIELD);
        try {
            OrderResult result = switch (messageType) {
                case MsgType.ORDER_SINGLE -> place(message);
                case MsgType.ORDER_CANCEL_REQUEST -> cancel(message);
                default -> throw new UnsupportedMessageType();
            };
            Session.sendToTarget(executionReport(message, result), sessionId);
        } catch (ArithmeticException exception) {
            throw new IncorrectDataFormat(Price.FIELD);
        } catch (SessionNotFound exception) {
            throw new IllegalStateException("FIX session disappeared", exception);
        }
    }

    private OrderResult place(Message message)
            throws FieldNotFound, IncorrectTagValue {
        String clientOrderId = message.getString(ClOrdID.FIELD);
        return tradingPort.submit(new NewOrderCommand(
                commandIds.incrementAndGet(),
                clientOrderId,
                accountId(message),
                message.getString(Symbol.FIELD),
                domainSide(message.getChar(quickfix.field.Side.FIELD)),
                BigDecimal.valueOf(message.getDouble(Price.FIELD))
                        .movePointRight(PRICE_SCALE)
                        .longValueExact(),
                BigDecimal.valueOf(message.getDouble(OrderQty.FIELD))
                        .longValueExact(),
                System.nanoTime()
        ));
    }

    private OrderResult cancel(Message message) throws FieldNotFound {
        return tradingPort.cancel(new CancelOrderCommand(
                commandIds.incrementAndGet(),
                message.getString(OrigClOrdID.FIELD),
                accountId(message),
                message.getString(Symbol.FIELD),
                System.nanoTime()
        ));
    }

    private static long accountId(Message message) throws FieldNotFound {
        return Long.parseLong(message.getString(Account.FIELD));
    }

    private static Side domainSide(char side) throws IncorrectTagValue {
        return switch (side) {
            case quickfix.field.Side.BUY -> Side.BUY;
            case quickfix.field.Side.SELL -> Side.SELL;
            default -> throw new IncorrectTagValue(quickfix.field.Side.FIELD);
        };
    }

    private static Message executionReport(
            Message request,
            OrderResult result
    ) throws FieldNotFound {
        Message report = new Message();
        report.getHeader().setString(MsgType.FIELD, MsgType.EXECUTION_REPORT);
        report.setString(OrderID.FIELD, Long.toString(result.orderId()));
        report.setString(ExecID.FIELD, Long.toString(result.sequence()));
        report.setChar(ExecType.FIELD, execType(result));
        report.setChar(OrdStatus.FIELD, orderStatus(result));
        report.setString(ClOrdID.FIELD, request.getString(ClOrdID.FIELD));
        report.setString(Symbol.FIELD, request.getString(Symbol.FIELD));
        if (request.isSetField(quickfix.field.Side.FIELD)) {
            report.setChar(
                    quickfix.field.Side.FIELD,
                    request.getChar(quickfix.field.Side.FIELD)
            );
        }
        report.setDouble(LeavesQty.FIELD, result.remainingQuantity());
        report.setDouble(CumQty.FIELD, result.filledQuantity());
        double averagePrice = result.executions().stream()
                .mapToLong(execution -> execution.price() * execution.quantity())
                .sum() / (double) Math.max(1, result.filledQuantity());
        report.setDouble(AvgPx.FIELD, averagePrice / Math.pow(10, PRICE_SCALE));
        return report;
    }

    private static char execType(OrderResult result) {
        return switch (result.status()) {
            case ACCEPTED -> ExecType.NEW;
            case PARTIALLY_FILLED -> ExecType.PARTIAL_FILL;
            case FILLED -> ExecType.FILL;
            case CANCELED -> ExecType.CANCELED;
            case REJECTED -> ExecType.REJECTED;
        };
    }

    private static char orderStatus(OrderResult result) {
        return switch (result.status()) {
            case ACCEPTED -> OrdStatus.NEW;
            case PARTIALLY_FILLED -> OrdStatus.PARTIALLY_FILLED;
            case FILLED -> OrdStatus.FILLED;
            case CANCELED -> OrdStatus.CANCELED;
            case REJECTED -> OrdStatus.REJECTED;
        };
    }
}
