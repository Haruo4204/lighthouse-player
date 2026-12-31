import sys,os
from fontTools.ttLib import TTFont
out="E:/lighthouse.dev/assets/fonts/subtitles"; os.makedirs(out,exist_ok=True)
base="fonts-npm/"
W=[("500Medium","", "Medium"),("600SemiBold"," Semibold","SemiBold"),("700Bold"," Bold","Bold")]
def rename(f,fam,ps):
    n=f["name"]
    keep=[r for r in n.names if r.nameID in(0,5,7,8,9,11,12,13,14)]
    n.names=keep
    for pid,enc,lang in((3,1,0x409),(1,0,0)):
        for i,v in((1,fam),(2,"Regular"),(3,ps),(4,fam),(6,ps)): n.setName(v,i,pid,enc,lang)
    f["OS/2"].usWeightClass=400; f["OS/2"].fsSelection=(f["OS/2"].fsSelection&~0x21)|0x40; f["head"].macStyle=0
for d,suffix,short in W:
    a=TTFont(f"{base}expo-google-fonts-inter-0.4.3/package/{d}/Inter_{d}.ttf")
    b=TTFont(f"{base}expo-google-fonts-noto-sans-arabic-0.4.3/package/{d}/NotoSansArabic_{d}.ttf")
    for f,n in((a,"inter"),(b,"arabic")):
        o=f["OS/2"];h=f["hhea"];print(n,d,f["head"].unitsPerEm,o.usWinAscent,o.usWinDescent,h.ascent,h.descent,len(f.getBestCmap()),0x41 in f.getBestCmap(),0x20 in f.getBestCmap(), f["name"].getDebugName(0),f["name"].getDebugName(13)[:60] if f["name"].getDebugName(13) else None)
    upm=b["head"].unitsPerEm
    # Same line box as the Latin face, so both scripts are set at a matching size.
    ia,id_=a["hhea"].ascent/a["head"].unitsPerEm,-a["hhea"].descent/a["head"].unitsPerEm
    scale=.93
    for f,k in((a,1),(b,scale)):
        u=f["head"].unitsPerEm; A,D=round(ia*k*u),round(id_*k*u)
        f["OS/2"].usWinAscent=A;f["OS/2"].usWinDescent=D;f["hhea"].ascent=A;f["hhea"].descent=-D;f["hhea"].lineGap=0
        f["OS/2"].sTypoAscender=A;f["OS/2"].sTypoDescender=-D;f["OS/2"].sTypoLineGap=0
    fam="Lighthouse Subtitles"+suffix
    rename(a,fam,f"LighthouseSubtitles-{short}"); rename(b,fam,f"LighthouseSubtitlesArabic-{short}")
    for t in("meta","DSIG","STAT"):
        for f in(a,b):
            if t in f: del f[t]
    a.save(f"{out}/1-{short}-Latin.ttf"); b.save(f"{out}/2-{short}-Arabic.ttf")
