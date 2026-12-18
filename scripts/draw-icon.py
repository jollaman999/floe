# Draws the Floe icon: python3 scripts/draw-icon.py assets
import sys, math
from PIL import Image, ImageDraw, ImageFilter
S=1024
def lerp(a,b,t): return tuple(int(a[i]+(b[i]-a[i])*t) for i in range(len(a)))
def draw():
    im=Image.new("RGBA",(S,S),(0,0,0,0))
    # gradient disc
    g=Image.new("RGBA",(S,S))
    gd=ImageDraw.Draw(g)
    top,bot=(76,52,214,255),(32,120,214,255)
    for y in range(S):
        gd.line((0,y,S,y),fill=lerp(top,bot,y/S))
    mask=Image.new("L",(S,S),0); ImageDraw.Draw(mask).rounded_rectangle((40,40,S-40,S-40),radius=230,fill=255)
    im.paste(g,(0,0),mask)
    d=ImageDraw.Draw(im)
    # water band
    wmask=Image.new("L",(S,S),0); ImageDraw.Draw(wmask).rectangle((0,700,S,S),fill=255)
    wmask=Image.composite(wmask,Image.new("L",(S,S),0),mask)
    water=Image.new("RGBA",(S,S),(18,60,140,255)); im.paste(water,(0,0),wmask)
    d=ImageDraw.Draw(im)
    def floe(x0,x1,ytop,h,skew):
        top=[(x0+skew,ytop),(x1-skew,ytop),(x1,ytop+40),(x0,ytop+40)]
        side=[(x0,ytop+40),(x1,ytop+40),(x1-20,ytop+40+h),(x0+20,ytop+40+h)]
        d.polygon(side,fill=(150,215,245,255))
        d.polygon(top,fill=(250,253,255,255))
    floe(120,450,660,70,40)
    floe(600,900,690,60,35)
    # dotted hop arc: from the left floe up and over to the cursor tip
    p0,p1,p2=(300,630),(400,150),(612,318)
    n=9
    for i in range(n):
        t=0.06+0.84*i/(n-1)
        x=(1-t)**2*p0[0]+2*(1-t)*t*p1[0]+t*t*p2[0]
        y=(1-t)**2*p0[1]+2*(1-t)*t*p1[1]+t*t*p2[1]
        r=12+8*t
        d.ellipse((x-r,y-r,x+r,y+r),fill=(255,214,64,255))
    # cursor
    ox,oy=640,330
    pts=[(0,0),(0,300),(72,232),(128,354),(182,330),(128,210),(228,210)]
    P=[(ox+x,oy+y) for x,y in pts]
    d.polygon(P,fill=(255,255,255,255),outline=(20,24,48,255),width=24)
    return im
big=draw(); big.save(sys.argv[1]+"/floe-1024.png")
sheet=Image.new("RGBA",(16+24+32+48+64+128+6*12,128),(236,236,236,255)); x=0
for s in (16,24,32,48,64,128):
    sm=big.resize((s,s),Image.LANCZOS); sm.save(f"{sys.argv[1]}/floe-{s}.png"); sheet.paste(sm,(x,128-s),sm); x+=s+12
sheet.save(sys.argv[1]+"/floe-sheet.png")
